//! The `redis_server` persona: the parts of Redis that PV's readiness check and allocation cleanup
//! use. Replies follow recordings of Redis 8.8.0 started with PV's rendered config. Keys live in
//! memory for as long as the persona runs, in Redis's default 16 logical databases.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use camino::Utf8PathBuf;
use redis_protocol::resp2::decode::decode;
use redis_protocol::resp2::encode::encode;
use redis_protocol::resp2::types::{OwnedFrame, Resp2Frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::{accept, fake::Started};

/// Redis's default `databases` setting, which PV's config keeps.
const DATABASES: usize = 16;

/// PV only checks key names, never the stored values.
type Keyspace = Arc<Mutex<[BTreeSet<String>; DATABASES]>>;

/// Handles `redis-server <config>`.
pub(crate) async fn start(argv: &[String]) -> Result<Started> {
    let Some(config_path) = argv.get(1) else {
        bail!("expected `redis-server <config>`");
    };
    let config = state::fs::read_to_string(&Utf8PathBuf::from(config_path))?;
    let (mut port, mut dir) = (None, None);
    for line in config.lines() {
        match line.trim().split_once(' ') {
            Some(("port", value)) => {
                port = Some(
                    value
                        .parse::<u16>()
                        .with_context(|| format!("port {value}"))?,
                );
            }
            // PV renders `dir` as a JSON string, which Redis's double-quoted values accept.
            Some(("dir", value)) => {
                dir = Some(
                    serde_json::from_str::<Utf8PathBuf>(value)
                        .with_context(|| format!("dir {value}"))?,
                );
            }
            _ => {}
        }
    }
    if let Some(dir) = dir
        && !state::fs::path_is_directory(&dir)?
    {
        bail!("Redis's dir {dir} doesn't exist");
    }
    let Some(port) = port else {
        bail!("{config_path} has no `port`");
    };
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("binding Redis port {port}"))?;
    let keyspace = Keyspace::default();
    tokio::spawn(async move {
        loop {
            tokio::spawn(serve_client(accept(&listener).await, keyspace.clone()));
        }
    });

    Ok(Started::Serving)
}

async fn serve_client(mut stream: TcpStream, keyspace: Keyspace) {
    let mut database = 0;
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..read]);
        // Pipelined commands arrive together; answer each complete one in order.
        loop {
            let (frame, used) = match decode(&buffer) {
                Ok(Some(decoded)) => decoded,
                Ok(None) => break,
                // ponytail: PV only sends RESP arrays, so Redis's inline commands aren't
                // emulated; anything else closes the connection.
                Err(_error) => return,
            };
            buffer.drain(..used);
            let Some(reply) = reply(&frame, &keyspace, &mut database) else {
                return;
            };
            let mut encoded = vec![0; reply.encode_len(false)];
            if encode(&mut encoded, &reply, false).is_err()
                || stream.write_all(&encoded).await.is_err()
            {
                return;
            }
        }
    }
}

/// Redis's reply to one of the commands PV and its tests send. `database` is the connection's
/// selected logical database.
fn reply(frame: &OwnedFrame, keyspace: &Keyspace, database: &mut usize) -> Option<OwnedFrame> {
    let OwnedFrame::Array(parts) = frame else {
        return None;
    };
    let arguments = parts
        .iter()
        .filter_map(|part| part.as_bytes())
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect::<Vec<_>>();
    let (command, rest) = arguments.split_first()?;

    let mut keyspace = keyspace.lock().unwrap_or_else(PoisonError::into_inner);
    let keys = &mut keyspace[*database];
    let ok = || OwnedFrame::SimpleString(b"OK".to_vec());
    Some(match (command.to_ascii_uppercase().as_str(), rest) {
        ("PING", []) => OwnedFrame::SimpleString(b"PONG".to_vec()),
        ("CLIENT", [name, ..]) if name.eq_ignore_ascii_case("SETINFO") => ok(),
        ("SELECT", [index])
            if let Ok(index) = index.parse::<usize>()
                && index < DATABASES =>
        {
            *database = index;
            ok()
        }
        ("SET", [key, _]) => {
            keys.insert(key.clone());
            ok()
        }
        ("EXISTS", [_, ..]) => count(rest.iter().filter(|key| keys.contains(*key)).count()),
        ("UNLINK", [_, ..]) => count(rest.iter().filter(|key| keys.remove(*key)).count()),
        ("SCAN", [cursor, options @ ..]) => scan(keys, cursor, options),
        _ => error(&format!(
            "ERR the pv-fake redis persona doesn't run {arguments:?}"
        )),
    })
}

/// `SCAN 0 MATCH <prefix>* COUNT <count>`: every matching key in one reply, with cursor 0 to end
/// the iteration. `COUNT` is only a hint, and real Redis also answers small keyspaces in one reply.
/// Only a prefix pattern is supported, which is all PV sends.
// ponytail: one reply, so deleting returned keys mid-iteration can't make the fake skip any. The
// real-artifact contract covers following a cursor across replies.
fn scan(keys: &BTreeSet<String>, cursor: &str, options: &[String]) -> OwnedFrame {
    let [match_keyword, pattern, count_keyword, count] = options else {
        return error("ERR syntax error");
    };
    let (Ok(0), Ok(1..), Some(prefix)) = (
        cursor.parse::<u64>(),
        count.parse::<u64>(),
        pattern.strip_suffix('*'),
    ) else {
        return error("ERR syntax error");
    };
    if !match_keyword.eq_ignore_ascii_case("MATCH")
        || !count_keyword.eq_ignore_ascii_case("COUNT")
        || prefix.contains(['*', '?', '[', '\\'])
    {
        return error("ERR syntax error");
    }

    let matches = keys
        .iter()
        .filter(|key| key.starts_with(prefix))
        .map(|key| OwnedFrame::BulkString(key.clone().into_bytes()))
        .collect();

    OwnedFrame::Array(vec![
        OwnedFrame::BulkString(b"0".to_vec()),
        OwnedFrame::Array(matches),
    ])
}

fn count(count: usize) -> OwnedFrame {
    OwnedFrame::Integer(i64::try_from(count).unwrap_or(i64::MAX))
}

fn error(message: &str) -> OwnedFrame {
    OwnedFrame::Error(message.to_owned())
}
