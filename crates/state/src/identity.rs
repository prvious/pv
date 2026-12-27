//! Identity rules shared by Project configuration, resource metadata and stored state.

pub(crate) const MAX_DNS_LABEL_LENGTH: usize = 63;
/// Ends every Project hostname. The domain is reserved, so no public website can have such a name.
pub const HOSTNAME_SUFFIX: &str = ".test";

/// Lowercase ASCII letters and digits, with runs of separators collapsed to one interior hyphen.
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            if separator {
                slug.push('-');
            }
            slug.push(character);
            separator = false;
        } else {
            separator = !slug.is_empty();
        }
    }
    slug
}

#[derive(Debug, Clone, Copy)]
pub enum HostnameError {
    Empty,
    Uppercase,
    Reserved,
    Suffix,
    TooLong,
    EmptyLabel,
    LongLabel,
    InvalidLabel,
}

impl HostnameError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Empty => "hostname must not be empty",
            Self::Uppercase => "hostname must be normalized lowercase",
            Self::Reserved => "`pv.test` is reserved",
            Self::Suffix => "hostname must end in `.test`",
            Self::TooLong => "hostname must be at most 253 bytes",
            Self::EmptyLabel => "hostname labels must not be empty",
            Self::LongLabel => "hostname labels must be at most 63 bytes",
            Self::InvalidLabel => {
                "hostname labels must contain only lowercase letters, numbers, or interior hyphens"
            }
        }
    }
}

/// Validate a fully normalized Project hostname, including the `.test` suffix.
pub fn validate_hostname(hostname: &str) -> Result<(), HostnameError> {
    if hostname.is_empty() {
        return Err(HostnameError::Empty);
    }
    if hostname.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(HostnameError::Uppercase);
    }
    if hostname == "pv.test" {
        return Err(HostnameError::Reserved);
    }
    if !hostname.ends_with(HOSTNAME_SUFFIX) {
        return Err(HostnameError::Suffix);
    }
    if hostname.len() > 253 {
        return Err(HostnameError::TooLong);
    }
    for label in hostname.split('.') {
        if label.is_empty() {
            return Err(HostnameError::EmptyLabel);
        }
        if label.len() > MAX_DNS_LABEL_LENGTH {
            return Err(HostnameError::LongLabel);
        }
        if label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(HostnameError::InvalidLabel);
        }
    }
    Ok(())
}

pub fn is_resource_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

pub fn is_allocation_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

pub fn is_ascii_word(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}
