use std::ffi::OsStr;
use std::path::Path;

use clap::ValueEnum;

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'\''"#))
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum Shell {
    Bash,
    #[cfg(unix)]
    Fish,
    #[cfg(unix)]
    Zsh,
    #[cfg(windows)]
    Powershell,
    #[cfg(windows)]
    Pwsh,
}

impl Shell {
    pub(crate) fn detect(shell_path: &OsStr) -> Option<Self> {
        #[cfg(unix)]
        let name = Path::new(shell_path).file_name()?;
        #[cfg(windows)]
        let name = Path::new(shell_path).file_stem()?;
        Self::value_variants()
            .iter()
            .copied()
            .find(|shell| name == shell.name())
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            #[cfg(windows)]
            Self::Powershell => "powershell",
            #[cfg(windows)]
            Self::Pwsh => "pwsh",
            #[cfg(unix)]
            Self::Fish => "fish",
            #[cfg(unix)]
            Self::Zsh => "zsh",
        }
    }

    pub(crate) fn env_script(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::Powershell | Self::Pwsh => state::app_release::POWERSHELL_ENV,
            #[cfg(windows)]
            Self::Bash => state::app_release::GIT_BASH_ENV,
            #[cfg(unix)]
            Self::Bash | Self::Zsh => POSIX_ENV_SCRIPT,
            #[cfg(unix)]
            Self::Fish => FISH_ENV_SCRIPT,
        }
    }

    pub(crate) fn completion_shell(self) -> clap_complete::Shell {
        match self {
            Self::Bash => clap_complete::Shell::Bash,
            #[cfg(windows)]
            Self::Powershell | Self::Pwsh => clap_complete::Shell::PowerShell,
            #[cfg(unix)]
            Self::Fish => clap_complete::Shell::Fish,
            #[cfg(unix)]
            Self::Zsh => clap_complete::Shell::Zsh,
        }
    }
}

#[cfg(unix)]
const POSIX_ENV_SCRIPT: &str = r#"pv_prepend_path() {
  case ":$PATH:" in
    *":$1:"*) ;;
    *) PATH="$1${PATH:+:$PATH}" ;;
  esac
}

export COMPOSER_HOME="$HOME/.pv/composer"
export COMPOSER_CACHE_DIR="$HOME/.pv/composer/cache"
pv_prepend_path "$HOME/.pv/composer/vendor/bin"
pv_prepend_path "$HOME/.pv/bin"
export PATH
unset -f pv_prepend_path

"#;

// Fish's set preserves the previous status. A failed contains followed by
// "or set" would make a successful first source look like an error.
#[cfg(unix)]
const FISH_ENV_SCRIPT: &str = r#"set -gx COMPOSER_HOME "$HOME/.pv/composer"
set -gx COMPOSER_CACHE_DIR "$HOME/.pv/composer/cache"
if not contains -- "$HOME/.pv/composer/vendor/bin" $PATH
  set -gx PATH "$HOME/.pv/composer/vendor/bin" $PATH
end
if not contains -- "$HOME/.pv/bin" $PATH
  set -gx PATH "$HOME/.pv/bin" $PATH
end

"#;
