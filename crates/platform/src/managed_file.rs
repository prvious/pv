//! Registration and resolver files share the ownership check and classification rules.
//! Keep the field names in diagnostics and resolver messages specific to each file.

#[cfg(target_os = "macos")]
pub(crate) const PLIST_MARKER: &str = "<!-- Managed by PV -->";

#[cfg(target_os = "macos")]
pub(crate) fn marked_plist(content: &str) -> Option<String> {
    let (declaration, body) = content.split_once("?>")?;
    Some(format!("{declaration}?>\n{PLIST_MARKER}{body}"))
}

macro_rules! managed_file_state {
    (
        $(#[$attribute:meta])*
        $state:ident($value:ident, $expected:ident, $actual:ident): $ty:ty,
        $(#[$inspection:meta])*
        $inspect:ident($config:ident, $marker:expr, $extract:expr)
    ) => {
        $(#[$attribute])*
        pub enum $state {
            Missing { path: Utf8PathBuf },
            Current { path: Utf8PathBuf, $value: $ty },
            Stale { path: Utf8PathBuf, $expected: Option<$ty>, $actual: Option<$ty> },
            Conflict { path: Utf8PathBuf },
            Unreadable { path: Utf8PathBuf, message: String },
        }

        impl $state {
            pub const fn status_name(&self) -> &'static str {
                match self {
                    Self::Missing { .. } => "missing",
                    Self::Current { .. } => "current",
                    Self::Stale { .. } => "stale",
                    Self::Conflict { .. } => "conflict",
                    Self::Unreadable { .. } => "unreadable",
                }
            }
        }

        $(#[$inspection])*
        pub fn $inspect(path: &Utf8Path, expected: Option<&$config>) -> $state {
            let path = path.to_owned();
            let content = match state::fs::read_optional_to_string(&path) {
                Ok(Some(content)) => content,
                Ok(None) => return $state::Missing { path },
                Err(error) => return $state::Unreadable { path, message: error.to_string() },
            };
            // A valid file without PV's own marker must never be adopted or rewritten.
            if !content.lines().any(|line| line.trim() == $marker) {
                return $state::Conflict { path };
            }
            match $config::parse(&content) {
                Some(actual) if expected.is_none_or(|expected| expected == &actual) => {
                    $state::Current { path, $value: ($extract)(actual) }
                }
                actual => $state::Stale {
                    path,
                    $expected: expected.cloned().map($extract),
                    $actual: actual.map($extract),
                },
            }
        }
    };
}

pub(crate) use managed_file_state;
