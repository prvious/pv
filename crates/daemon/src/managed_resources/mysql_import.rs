//! Import owners live with their MySQL data. PV holds JobsLock during import,
//! reconciliation and worktree cleanup, so a still-unlocked owner from another
//! operation belongs to an interrupted import.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, MySqlConnection, Row};
use state::identity::is_ascii_word;

use super::sql::{DatabaseAction, SqlEngine};
use crate::{DaemonError, Result};

// Keep the grant explicit even though MySQL currently reports this set as
// ALL PRIVILEGES at database level. No global privileges or GRANT OPTION.
const PRIVILEGES: &str = "SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX, REFERENCES, \
    LOCK TABLES, CREATE TEMPORARY TABLES, CREATE VIEW, SHOW VIEW, TRIGGER, CREATE ROUTINE, \
    ALTER ROUTINE, EXECUTE, EVENT";

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Scope {
    project: String,
    targets: BTreeSet<String>,
}

impl Scope {
    // MySQL limits account names to 32 characters. Check the full scope on
    // reuse so even a name collision cannot give an import another owner's grants.
    fn username(&self) -> Result<String> {
        let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(self)?));
        Ok(format!("pv_import_{}", &hash[..22]))
    }
}

/// A locked owner for precisely the approved physical databases on this track.
/// Its one-import password belongs only in the private mysql client option file.
pub struct MysqlImportAccount {
    username: String,
    password: String,
}

impl MysqlImportAccount {
    /// Validate the planned grants before confirmation and again on the
    /// connection that will issue them. Return MySQL's grant matching mode.
    pub async fn check_targets(
        connection: &mut MySqlConnection,
        targets: &[String],
    ) -> Result<bool> {
        let (partial_revokes, mandatory_roles): (bool, String) =
            sqlx::query_as("SELECT @@GLOBAL.partial_revokes, @@GLOBAL.mandatory_roles")
                .fetch_one(connection)
                .await?;
        if !mandatory_roles.is_empty() {
            return Err(DaemonError::MysqlImportAccount(
                "mandatory roles prevent PV from limiting access to the planned databases"
                    .to_owned(),
            ));
        }
        if let Some(target) = targets
            .iter()
            .find(|target| grant_database(target, partial_revokes).len() > 64)
        {
            return Err(DaemonError::MysqlImportAccount(format!(
                "the grant for {target} exceeds MySQL's 64-character limit after escaping underscores. Map the source to a shorter allocation"
            )));
        }
        Ok(partial_revokes)
    }

    pub async fn prepare(
        connection: &mut MySqlConnection,
        project: &str,
        targets: &[String],
    ) -> Result<Self> {
        // Account attributes and identifiers below contain only PV-generated
        // names. MySQL doesn't accept placeholders for GRANT identifiers.
        if !is_ascii_word(project)
            || targets.is_empty()
            || targets
                .iter()
                .any(|target| !is_ascii_word(target) || target.len() > 63)
        {
            return Err(DaemonError::MysqlImportAccount(
                "invalid import scope".to_owned(),
            ));
        }
        let scope = Scope {
            project: project.to_owned(),
            targets: targets.iter().cloned().collect(),
        };
        let username = scope.username()?;
        let account = account_name(&username);
        let partial_revokes = Self::check_targets(connection, targets).await?;
        // Always rotate the credential while locked, including after a crash.
        // The password is never interpolated into SQL or retained in pv.db.
        let owners = recover_owners(connection, targets).await?;
        let authentication = "IDENTIFIED BY RANDOM PASSWORD ACCOUNT LOCK";
        let statement = if owners.iter().any(|(_, owner)| *owner == scope) {
            format!("ALTER USER {account} {authentication}")
        } else {
            // Never take over an existing account just because its name matches.
            let attributes = serde_json::json!({ "pv_import": scope });
            format!("CREATE USER {account} {authentication} ATTRIBUTE '{attributes}'")
        };
        let row = sqlx::raw_sql(AssertSqlSafe(statement))
            .fetch_one(&mut *connection)
            .await?;
        let password: String = row.try_get("generated password")?;
        if password.is_empty() || password.chars().any(char::is_control) {
            return Err(DaemonError::MysqlImportAccount(
                "invalid generated password format".to_owned(),
            ));
        }

        let mut expected = BTreeSet::from([format!("GRANT USAGE ON *.* TO {account}")]);
        for target in &scope.targets {
            let create = DatabaseAction::Create.statement(SqlEngine::Mysql, target)?;
            sqlx::query(AssertSqlSafe(create))
                .execute(&mut *connection)
                .await?;
            let database = grant_database(target, partial_revokes);
            sqlx::raw_sql(AssertSqlSafe(format!(
                "GRANT {PRIVILEGES} ON `{database}`.* TO {account}"
            )))
            .execute(&mut *connection)
            .await?;
            expected.insert(format!(
                "GRANT ALL PRIVILEGES ON `{database}`.* TO {account}"
            ));
        }
        // Check the server's effective spelling of every grant before allowing
        // a login. Extra grants, roles or an unexpected format fail closed.
        let grants =
            sqlx::query_scalar::<_, String>(AssertSqlSafe(format!("SHOW GRANTS FOR {account}")))
                .fetch_all(&mut *connection)
                .await?;
        if grants.into_iter().collect::<BTreeSet<_>>() != expected {
            return Err(DaemonError::MysqlImportAccount(format!(
                "MySQL grants for {username} do not match the planned databases"
            )));
        }

        Ok(Self { username, password })
    }

    pub fn client_options(&self) -> String {
        let password = self.password.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "[client]\nuser={}\npassword=\"{password}\"\n",
            self.username
        )
    }

    pub async fn unlock(&self, connection: &mut MySqlConnection) -> Result<()> {
        let account = account_name(&self.username);
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER USER {account} ACCOUNT UNLOCK"
        )))
        .execute(connection)
        .await?;
        Ok(())
    }

    pub async fn lock(&self, connection: &mut MySqlConnection) -> Result<()> {
        lock(connection, &self.username).await
    }
}

fn account_name(username: &str) -> String {
    format!("`{username}`@`127.0.0.1`")
}

fn grant_database(database: &str, partial_revokes: bool) -> String {
    // Even inside backticks, _ matches any one character in a schema grant
    // unless partial_revokes is enabled. PV database names never contain %.
    if partial_revokes {
        database.to_owned()
    } else {
        database.replace('_', "\\_")
    }
}

async fn lock(connection: &mut MySqlConnection, username: &str) -> Result<()> {
    let account = account_name(username);
    sqlx::raw_sql(AssertSqlSafe(format!("ALTER USER {account} ACCOUNT LOCK")))
        .execute(connection)
        .await?;
    Ok(())
}

pub(super) async fn recover(connection: &mut MySqlConnection) -> Result<()> {
    recover_owners(connection, &[]).await?;
    Ok(())
}

/// Lock any unlocked owners and return those covering at least one target.
/// Regular allocation reconciliation only needs to lock interrupted logins.
/// Recognize only accounts whose recorded scope and generated name agree.
/// Matching a prefix alone would claim users PV didn't create.
async fn recover_owners(
    connection: &mut MySqlConnection,
    targets: &[String],
) -> Result<Vec<(String, Scope)>> {
    let accounts: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT User, User_attributes->>'$.metadata.pv_import', account_locked='Y' \
         FROM mysql.user WHERE Host='127.0.0.1' AND (NOT ? OR account_locked='N') \
         AND User_attributes->'$.metadata.pv_import' IS NOT NULL",
    )
    .bind(targets.is_empty())
    .fetch_all(&mut *connection)
    .await?;
    let mut owners = Vec::new();
    for (username, metadata, locked) in accounts {
        if let Ok(scope) = serde_json::from_str::<Scope>(&metadata)
            && scope.username()? == username
        {
            if !locked {
                lock(connection, &username).await?;
            }
            if targets.iter().any(|target| scope.targets.contains(target)) {
                owners.push((username, scope));
            }
        }
    }
    // ACCOUNT LOCK prevents a new login but a surviving client may still
    // have buffered statements. Check even already-locked owners on retry.
    if !owners.is_empty() {
        let connected = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT USER FROM performance_schema.processlist WHERE USER IS NOT NULL",
        )
        .fetch_all(&mut *connection)
        .await?;
        if owners.iter().any(|(user, _)| connected.contains(user)) {
            return Err(DaemonError::MysqlImportActive);
        }
    }
    Ok(owners)
}

/// DROP DATABASE leaves schema grants behind. Retire each one on worktree
/// cleanup, retaining the definer until its last database has been removed.
pub(super) async fn drop_database(
    connection: &mut MySqlConnection,
    target: &str,
    statement: AssertSqlSafe<String>,
) -> Result<()> {
    let owners = recover_owners(connection, &[target.to_owned()]).await?;
    sqlx::query(statement).execute(&mut *connection).await?;
    for (username, _) in owners {
        let grants = sqlx::query_scalar::<_, String>(
            "SELECT Db FROM mysql.db WHERE User=? AND Host='127.0.0.1'",
        )
        .bind(&username)
        .fetch_all(&mut *connection)
        .await?;
        // Use the spelling recorded at grant time. The server setting can
        // change between an import and the worktree's eventual deletion.
        let escaped = target.replace('_', "\\_");
        let granted = grants
            .iter()
            .find(|name| *name == target || **name == escaped);
        let account = account_name(&username);
        let statement = match (grants.len(), granted) {
            (0, _) | (1, Some(_)) => format!("DROP USER {account}"),
            (_, Some(database)) => {
                format!("REVOKE ALL PRIVILEGES ON `{database}`.* FROM {account}")
            }
            (_, None) => continue,
        };
        sqlx::raw_sql(AssertSqlSafe(statement))
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}
