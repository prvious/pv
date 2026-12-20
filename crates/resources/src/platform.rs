use crate::error::{ResourcesError, Result};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactPlatform {
    Any,
    Native(TargetPlatform),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TargetPlatform {
    DarwinArm64,
    DarwinAmd64,
    LinuxAmd64,
    LinuxArm64,
    WindowsAmd64,
}

impl ArtifactPlatform {
    pub fn new(value: &str) -> Result<Self> {
        match value {
            "any" => Ok(Self::Any),
            _ => TargetPlatform::new(value).map(Self::Native),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Native(platform) => platform.as_str(),
        }
    }

    pub fn matches(self, target: TargetPlatform) -> bool {
        self == Self::Any || self == Self::Native(target)
    }
}

impl TargetPlatform {
    pub fn current() -> Result<Self> {
        target_platform_for(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub fn new(value: &str) -> Result<Self> {
        match value {
            "darwin-arm64" => Ok(Self::DarwinArm64),
            "darwin-amd64" => Ok(Self::DarwinAmd64),
            "linux-amd64" => Ok(Self::LinuxAmd64),
            "linux-arm64" => Ok(Self::LinuxArm64),
            "windows-amd64" => Ok(Self::WindowsAmd64),
            _ => Err(ResourcesError::UnsupportedPlatform {
                platform: value.to_string(),
            }),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DarwinArm64 => "darwin-arm64",
            Self::DarwinAmd64 => "darwin-amd64",
            Self::LinuxAmd64 => "linux-amd64",
            Self::LinuxArm64 => "linux-arm64",
            Self::WindowsAmd64 => "windows-amd64",
        }
    }

    pub fn shared_library_suffix(self) -> &'static str {
        match self {
            Self::DarwinArm64 | Self::DarwinAmd64 => ".dylib",
            Self::LinuxAmd64 | Self::LinuxArm64 => ".so",
            Self::WindowsAmd64 => ".dll",
        }
    }

    pub fn openssl_library_names(self) -> [&'static str; 2] {
        match self {
            Self::DarwinArm64 | Self::DarwinAmd64 => ["libcrypto.3.dylib", "libssl.3.dylib"],
            Self::LinuxAmd64 | Self::LinuxArm64 => ["libcrypto.so.3", "libssl.so.3"],
            Self::WindowsAmd64 => ["libcrypto-3-x64.dll", "libssl-3-x64.dll"],
        }
    }
}

fn target_platform_for(operating_system: &str, architecture: &str) -> Result<TargetPlatform> {
    match (operating_system, architecture) {
        ("macos", "aarch64") => Ok(TargetPlatform::DarwinArm64),
        ("macos", "x86_64") => Ok(TargetPlatform::DarwinAmd64),
        ("linux", "x86_64") => Ok(TargetPlatform::LinuxAmd64),
        ("linux", "aarch64") => Ok(TargetPlatform::LinuxArm64),
        ("windows", "x86_64") => Ok(TargetPlatform::WindowsAmd64),
        _ => Err(ResourcesError::UnsupportedPlatform {
            platform: format!("{operating_system}-{architecture}"),
        }),
    }
}

impl fmt::Display for ArtifactPlatform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl fmt::Display for TargetPlatform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{TargetPlatform, target_platform_for};
    use crate::ResourcesError;

    #[test]
    fn target_platform_for_selects_native_targets() {
        let cases = [
            ("macos", "aarch64", Ok(TargetPlatform::DarwinArm64)),
            ("macos", "x86_64", Ok(TargetPlatform::DarwinAmd64)),
            ("linux", "x86_64", Ok(TargetPlatform::LinuxAmd64)),
            ("linux", "aarch64", Ok(TargetPlatform::LinuxArm64)),
            (
                "linux",
                "riscv64",
                Err(ResourcesError::UnsupportedPlatform {
                    platform: "linux-riscv64".to_string(),
                }),
            ),
            ("windows", "x86_64", Ok(TargetPlatform::WindowsAmd64)),
            (
                "windows",
                "aarch64",
                Err(ResourcesError::UnsupportedPlatform {
                    platform: "windows-aarch64".to_string(),
                }),
            ),
        ];

        for (operating_system, architecture, expected) in cases {
            assert_eq!(
                target_platform_for(operating_system, architecture),
                expected
            );
        }
    }
}
