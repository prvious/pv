use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileMetrics {
    #[default]
    Default,
    All,
}

impl ProfileMetrics {
    // SPX's last four counters read Linux procfs. Elsewhere they return
    // constant zeros, indistinguishable in a report from measured zeros.
    pub fn keys(self) -> &'static str {
        match self {
            Self::Default => "wt,zm",
            Self::All if cfg!(target_os = "linux") => {
                "wt,ct,it,zm,zmac,zmab,zmfc,zmfb,zgr,zgb,zgc,zif,zil,zuc,zuf,zuo,zo,ze,mor,io,ior,iow"
            }
            Self::All => "wt,ct,it,zm,zmac,zmab,zmfc,zmfb,zgr,zgb,zgc,zif,zil,zuc,zuf,zuo,zo,ze",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebProfile {
    pub next: Option<NonZeroU32>,
    pub route: Option<String>,
    pub metrics: ProfileMetrics,
}

impl WebProfile {
    pub fn filter(&self) -> Result<(&str, &str), &'static str> {
        let Some(route) = self.route.as_deref() else {
            return Ok(("", ""));
        };
        if let Some((method, path)) = route.split_once(' ')
            && !method.is_empty()
            && method.bytes().all(|byte| byte.is_ascii_uppercase())
            && path.starts_with('/')
            && path
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !b"?#<>\"{}|\\^`".contains(&byte))
            && path.split('%').skip(1).all(|suffix| {
                suffix
                    .as_bytes()
                    .get(..2)
                    .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
            })
        {
            return Ok((method, path));
        }
        Err("use --route 'METHOD /path' with a URL-escaped path and no query string or fragment")
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ProfileAction {
    Start(WebProfile),
    Command { pid: u32, metrics: ProfileMetrics },
    Stop { id: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileStatus {
    pub id: String,
    pub active: bool,
    pub admitted: u32,
    pub pending: u32,
}
