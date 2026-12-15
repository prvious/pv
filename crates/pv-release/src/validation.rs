use resources::identity::valid_artifact_path;
use url::Url;

pub(crate) fn non_empty<T: AsRef<str>>(field: &str, value: T) -> Result<T, String> {
    if value.as_ref().trim().is_empty() {
        Err(format!("{field} must not be empty"))
    } else {
        Ok(value)
    }
}

pub(crate) fn validate_https_url(field: &str, value: &str) -> Result<(), String> {
    non_empty(field, value)?;
    if !value.contains('\\')
        && let Ok(parsed) = Url::parse(value)
        && parsed.scheme() == "https"
        && parsed.host_str().is_some()
    {
        return Ok(());
    }
    Err(format!("{field} must be an https URL with a host"))
}

pub(crate) fn validate_provenance(
    recipe: &str,
    commit: &str,
    build_run_id: &str,
) -> Result<(), String> {
    validate_relative_path("recipe", recipe)?;
    if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("pv_commit must be a 40-character hex commit".into());
    }
    non_empty("build_run_id", build_run_id)?;
    Ok(())
}

pub(crate) fn validate_relative_path(field: &str, value: &str) -> Result<(), String> {
    if valid_artifact_path(value) {
        Ok(())
    } else {
        Err(format!("{field} contains invalid relative path `{value}`"))
    }
}

pub(crate) fn validate_file_list(field: &str, files: &[String]) -> Result<(), String> {
    files
        .iter()
        .try_for_each(|file| validate_relative_path(field, file))
}

pub(crate) fn validate_legal_files(licenses: &[String], notices: &[String]) -> Result<(), String> {
    validate_file_list("license_files", licenses)?;
    validate_file_list("notice_files", notices)
}

pub(crate) fn validate_object_key(field: &str, key: &str, expected: String) -> Result<(), String> {
    validate_relative_path(field, key)?;
    if key != expected {
        return Err(format!("{field} must be `{expected}`"));
    }
    Ok(())
}

pub(crate) fn artifact_url(base_url: &str, object_key: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        object_key.trim_start_matches('/')
    )
}
