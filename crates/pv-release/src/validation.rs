use camino::Utf8Path;
use url::Url;

pub(crate) fn validate_https_url(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if !value.contains('\\')
        && let Ok(parsed) = Url::parse(value)
        && parsed.scheme() == "https"
        && parsed.host_str().is_some()
    {
        return Ok(());
    }
    Err(format!("{field} must be an https URL with a host"))
}

pub(crate) fn validate_commit(value: &str) -> Result<(), &'static str> {
    if value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("pv_commit must be a 40-character hex commit")
    }
}

pub(crate) fn relative_path_is_valid(value: &str) -> bool {
    let candidate = Utf8Path::new(value);
    !candidate.is_absolute()
        && !value.is_empty()
        && !value.contains('\\')
        && !value.split('/').any(str::is_empty)
        && !candidate
            .components()
            .any(|component| matches!(component.as_str(), "." | ".."))
}

pub(crate) fn artifact_url(base_url: &str, object_key: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        object_key.trim_start_matches('/')
    )
}
