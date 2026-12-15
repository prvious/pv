use crate::validation::{relative_path_is_valid, validate_https_url};
use camino::{Utf8Path, Utf8PathBuf};
use resources::{
    ArtifactPlatform, PvVersion, ResourceName, ResourcesError, Sha256Digest, TrackName,
};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fmt::Display;

const NATIVE_PLATFORMS: &[&str] = &["darwin-arm64", "darwin-amd64", "linux-amd64", "linux-arm64"];

const REQUIRED_PHP_EXTENSIONS: &[&str] = &[
    "bcmath",
    "ctype",
    "curl",
    "dom",
    "exif",
    "fileinfo",
    "filter",
    "ftp",
    "gd",
    "hash",
    "iconv",
    "intl",
    "json",
    "libxml",
    "mbstring",
    "mysqli",
    "opcache",
    "openssl",
    "pcntl",
    "pcre",
    "pdo",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "phar",
    "posix",
    "session",
    "simplexml",
    "sockets",
    "sodium",
    "sqlite3",
    "tokenizer",
    "xml",
    "xmlreader",
    "xmlwriter",
    "zip",
    "zlib",
];

const PHP_DEPLOYMENT_TARGET: &str = "13.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackingRecipeKind {
    Redis,
    Mysql,
    Postgres,
    Mailpit,
    Rustfs,
    Caddy,
}

#[derive(Clone, Debug)]
pub struct BackingRecipe {
    kind: BackingRecipeKind,
    pub(crate) header: RecipeHeader,
    pub(crate) payload_paths: Vec<String>,
    pub(crate) tracks: Vec<BackingTrack>,
}

#[derive(Clone, Debug)]
pub(crate) struct BackingTrack {
    name: TrackName,
    upstream_version: String,
    sources: Vec<BackingSource>,
}

#[derive(Clone, Debug)]
struct BackingSource {
    platform: Option<ArtifactPlatform>,
    source_url: String,
    source_sha256: Sha256Digest,
}

#[derive(Clone, Debug)]
pub struct PhpRecipe {
    pub(crate) header: RecipeHeader,
    php: PhpSettings,
    frankenphp: FrankenphpSettings,
    pub(crate) tracks: Vec<PhpTrack>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecipeHeader {
    pub path: Utf8PathBuf,
    kind: &'static str,
    default_track: TrackName,
    pub platforms: Vec<ArtifactPlatform>,
    pub minimum_pv_version: PvVersion,
    pub pv_build_revision: String,
    pub license_files: Vec<String>,
    pub notice_files: Vec<String>,
}

#[derive(Clone, Debug)]
struct PhpSettings {
    deployment_target: String,
    default_extensions: Vec<String>,
    optional_extensions: Vec<String>,
    expected_extensions: Vec<String>,
    rar_source_revision: String,
    rar_source_url: String,
    rar_source_sha256: Sha256Digest,
}

#[derive(Clone, Debug)]
struct FrankenphpSettings {
    version: String,
    source_url: String,
    source_sha256: Sha256Digest,
}

#[derive(Clone, Debug)]
pub(crate) struct PhpTrack {
    name: TrackName,
    php_version: String,
    php_source_url: String,
    php_source_sha256: Sha256Digest,
}

#[derive(Clone, Debug)]
pub struct ComposerRecipe {
    pub(crate) header: RecipeHeader,
    track: ComposerTrack,
}

#[derive(Clone, Debug)]
struct ComposerTrack {
    name: TrackName,
    upstream_version: String,
    source_url: String,
    source_sha256: Sha256Digest,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhpRecipe {
    recipe: RawRecipeHeader,
    php: RawPhpSettings,
    frankenphp: RawFrankenphpSettings,
    #[serde(default)]
    tracks: Vec<RawPhpTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawComposerRecipe {
    recipe: RawRecipeHeader,
    #[serde(default)]
    tracks: Vec<RawComposerTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackingRecipe {
    recipe: RawRecipeHeader,
    artifact: RawBackingArtifact,
    #[serde(default)]
    tracks: Vec<RawBackingTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecipeHeader {
    resources: Vec<String>,
    default_track: String,
    platforms: Vec<String>,
    minimum_pv_version: String,
    pv_build_revision: String,
    license_files: Vec<String>,
    #[serde(default)]
    notice_files: Vec<String>,
}

#[derive(Clone, Copy)]
enum LegalFilePolicy {
    ExactStandard,
    StandardPlusAdditional,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhpSettings {
    deployment_target: String,
    default_extensions: Vec<String>,
    optional_extensions: Vec<String>,
    expected_extensions: Vec<String>,
    rar_source_revision: String,
    rar_source_url: String,
    rar_source_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFrankenphpSettings {
    version: String,
    source_url: String,
    source_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhpTrack {
    name: String,
    php_version: String,
    php_source_url: String,
    php_source_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawComposerTrack {
    name: String,
    upstream_version: String,
    source_url: String,
    source_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackingArtifact {
    payload_paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackingTrack {
    name: String,
    upstream_version: String,
    source_url: Option<String>,
    source_sha256: Option<String>,
    #[serde(default)]
    sources: Vec<RawBackingSource>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackingSource {
    platform: String,
    source_url: String,
    source_sha256: String,
}

impl BackingRecipeKind {
    pub fn resource_name(self) -> &'static str {
        match self {
            Self::Redis => "redis",
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
            Self::Mailpit => "mailpit",
            Self::Rustfs => "rustfs",
            Self::Caddy => "caddy",
        }
    }

    pub(crate) fn recipe_kind(self) -> &'static str {
        match self {
            Self::Redis => "Redis recipe",
            Self::Mysql => "MySQL recipe",
            Self::Postgres => "Postgres recipe",
            Self::Mailpit => "Mailpit recipe",
            Self::Rustfs => "RustFS recipe",
            Self::Caddy => "Caddy recipe",
        }
    }
}

impl BackingRecipe {
    pub fn from_toml(
        path: &Utf8Path,
        kind: BackingRecipeKind,
        content: &str,
    ) -> crate::Result<Self> {
        let raw: RawBackingRecipe =
            toml::from_str(content).map_err(|error| invalid(path, error))?;
        Self::from_raw(path, kind, raw)
    }

    pub fn load(path: &Utf8Path, kind: BackingRecipeKind) -> crate::Result<Self> {
        let content = read_to_string(path)?;
        Self::from_toml(path, kind, &content)
    }

    fn from_raw(
        path: &Utf8Path,
        kind: BackingRecipeKind,
        raw: RawBackingRecipe,
    ) -> crate::Result<Self> {
        let header = RecipeHeader::from_raw(
            path,
            raw.recipe,
            kind.recipe_kind(),
            LegalFilePolicy::StandardPlusAdditional,
            &[kind.resource_name()],
            NATIVE_PLATFORMS,
        )?;

        if raw.artifact.payload_paths.is_empty() {
            return Err(invalid(path, "artifact.payload_paths must not be empty"));
        }
        validate_relative_file_list(path, "artifact.payload_paths", &raw.artifact.payload_paths)?;
        let names = parse_names(
            path,
            "track",
            raw.tracks.iter().map(|track| track.name.clone()),
            TrackName::new,
        )?;
        let tracks = names
            .into_iter()
            .zip(raw.tracks)
            .map(|(name, track)| BackingTrack::from_raw(path, name, &header.platforms, track))
            .collect::<crate::Result<Vec<_>>>()?;
        validate_default_track_exists(
            path,
            &header.default_track,
            tracks.iter().map(|track| &track.name),
        )?;

        Ok(Self {
            kind,
            header,
            payload_paths: raw.artifact.payload_paths,
            tracks,
        })
    }
}

impl BackingTrack {
    fn source_for_platform(
        &self,
        path: &Utf8Path,
        platform: ArtifactPlatform,
    ) -> crate::Result<&BackingSource> {
        self.sources
            .iter()
            .find(|source| match source.platform {
                Some(candidate) => candidate == platform,
                None => true,
            })
            .ok_or_else(|| {
                invalid(
                    path,
                    format!(
                        "backing recipe track `{}` has no source for platform `{platform}`",
                        self.name
                    ),
                )
            })
    }

    fn from_raw(
        path: &Utf8Path,
        name: TrackName,
        platforms: &[ArtifactPlatform],
        raw: RawBackingTrack,
    ) -> crate::Result<Self> {
        let upstream_version =
            require_non_empty(path, "upstream_version", &raw.upstream_version)?.to_string();
        let sources = parse_backing_sources(path, platforms, raw)?;

        Ok(Self {
            name,
            upstream_version,
            sources,
        })
    }
}

impl BackingSource {
    fn common(path: &Utf8Path, source_url: String, source_sha256: String) -> crate::Result<Self> {
        Ok(Self {
            platform: None,
            source_url: parse_https_url(path, "source_url", source_url)?,
            source_sha256: Sha256Digest::new(source_sha256)
                .map_err(|error| invalid_identity(path, "source_sha256", error))?,
        })
    }

    fn platform_specific(path: &Utf8Path, raw: RawBackingSource) -> crate::Result<Self> {
        Ok(Self {
            platform: Some(
                ArtifactPlatform::new(&raw.platform)
                    .map_err(|error| invalid_identity(path, "sources.platform", error))?,
            ),
            source_url: parse_https_url(path, "sources.source_url", raw.source_url)?,
            source_sha256: Sha256Digest::new(raw.source_sha256)
                .map_err(|error| invalid_identity(path, "sources.source_sha256", error))?,
        })
    }
}

impl PhpRecipe {
    pub fn from_toml(path: &Utf8Path, content: &str) -> crate::Result<Self> {
        let raw: RawPhpRecipe = toml::from_str(content).map_err(|error| invalid(path, error))?;
        Self::from_raw(path, raw)
    }

    pub fn load(path: &Utf8Path) -> crate::Result<Self> {
        let content = read_to_string(path)?;
        Self::from_toml(path, &content)
    }

    pub fn default_extensions(&self) -> &[String] {
        &self.php.default_extensions
    }

    pub fn expected_extensions(&self) -> &[String] {
        &self.php.expected_extensions
    }

    fn from_raw(path: &Utf8Path, raw: RawPhpRecipe) -> crate::Result<Self> {
        let header = RecipeHeader::from_raw(
            path,
            raw.recipe,
            "PHP recipe",
            LegalFilePolicy::ExactStandard,
            &["frankenphp", "php"],
            NATIVE_PLATFORMS,
        )?;

        let php = PhpSettings::from_raw(path, raw.php)?;
        let frankenphp = FrankenphpSettings::from_raw(path, raw.frankenphp)?;
        let names = parse_names(
            path,
            "track",
            raw.tracks.iter().map(|track| track.name.clone()),
            TrackName::new,
        )?;
        let tracks = names
            .into_iter()
            .zip(raw.tracks)
            .map(|(name, track)| PhpTrack::from_raw(path, name, track))
            .collect::<crate::Result<Vec<_>>>()?;
        validate_default_track_exists(
            path,
            &header.default_track,
            tracks.iter().map(|track| &track.name),
        )?;

        Ok(Self {
            header,
            php,
            frankenphp,
            tracks,
        })
    }
}

impl RecipeHeader {
    fn from_raw(
        path: &Utf8Path,
        raw: RawRecipeHeader,
        kind: &'static str,
        legal_file_policy: LegalFilePolicy,
        expected_resources: &[&str],
        expected_platforms: &[&str],
    ) -> crate::Result<Self> {
        if raw.resources.is_empty() {
            return Err(invalid(path, "recipe.resources must not be empty"));
        }
        let resources = parse_names(path, "resource", raw.resources, ResourceName::new)?;
        let default_track = TrackName::new(raw.default_track)
            .map_err(|error| invalid_identity(path, "default_track", error))?;
        if raw.platforms.is_empty() {
            return Err(invalid(path, "recipe.platforms must not be empty"));
        }
        let platforms = parse_names(path, "platform", raw.platforms, |value| {
            ArtifactPlatform::new(&value)
        })?;
        let minimum_pv_version = PvVersion::parse(raw.minimum_pv_version)
            .map_err(|error| invalid_identity(path, "minimum_pv_version", error))?;
        let pv_build_revision =
            require_non_empty(path, "pv_build_revision", &raw.pv_build_revision)?.to_string();
        validate_relative_file_list(path, "license_files", &raw.license_files)?;
        validate_relative_file_list(path, "notice_files", &raw.notice_files)?;
        match legal_file_policy {
            LegalFilePolicy::ExactStandard => {
                validate_exact_file_list(path, "license_files", &raw.license_files, &["LICENSE"])?;
                validate_exact_file_list(path, "notice_files", &raw.notice_files, &["NOTICE"])?;
            }
            LegalFilePolicy::StandardPlusAdditional => {
                validate_required_file(path, "license_files", &raw.license_files, "LICENSE")?;
                validate_required_file(path, "notice_files", &raw.notice_files, "NOTICE")?;
            }
        }

        validate_exact_names(
            path,
            kind,
            "resources",
            resources.iter().map(ResourceName::as_str),
            expected_resources,
        )?;
        validate_exact_names(
            path,
            kind,
            "platforms",
            platforms.iter().map(|platform| platform.as_str()),
            expected_platforms,
        )?;
        Ok(Self {
            path: path.to_path_buf(),
            kind,
            default_track,
            platforms,
            minimum_pv_version,
            pv_build_revision,
            license_files: raw.license_files,
            notice_files: raw.notice_files,
        })
    }
}

impl PhpSettings {
    fn from_raw(path: &Utf8Path, raw: RawPhpSettings) -> crate::Result<Self> {
        validate_deployment_target(path, &raw.deployment_target)?;
        validate_expected_extensions(path, &raw.expected_extensions)?;
        validate_extension_list(path, "php.default_extensions", &raw.default_extensions)?;
        validate_build_extensions(path, &raw.default_extensions, &raw.expected_extensions)?;
        validate_extension_list(path, "php.optional_extensions", &raw.optional_extensions)?;
        validate_extension_lists_do_not_overlap(
            path,
            "php.default_extensions",
            &raw.default_extensions,
            "php.optional_extensions",
            &raw.optional_extensions,
        )?;
        let rar_source_revision =
            require_non_empty(path, "php.rar_source_revision", &raw.rar_source_revision)?
                .to_string();
        let rar_source_url = parse_https_url(path, "php.rar_source_url", raw.rar_source_url)?;
        let rar_source_sha256 = Sha256Digest::new(raw.rar_source_sha256)
            .map_err(|error| invalid_identity(path, "php.rar_source_sha256", error))?;

        Ok(Self {
            deployment_target: raw.deployment_target,
            default_extensions: raw.default_extensions,
            optional_extensions: raw.optional_extensions,
            expected_extensions: raw.expected_extensions,
            rar_source_revision,
            rar_source_url,
            rar_source_sha256,
        })
    }
}

impl FrankenphpSettings {
    fn from_raw(path: &Utf8Path, raw: RawFrankenphpSettings) -> crate::Result<Self> {
        let version = require_non_empty(path, "frankenphp.version", &raw.version)?.to_string();
        let source_url = parse_https_url(path, "frankenphp.source_url", raw.source_url)?;
        let source_sha256 = Sha256Digest::new(raw.source_sha256)
            .map_err(|error| invalid_identity(path, "frankenphp.source_sha256", error))?;

        Ok(Self {
            version,
            source_url,
            source_sha256,
        })
    }
}

impl PhpTrack {
    fn from_raw(path: &Utf8Path, name: TrackName, raw: RawPhpTrack) -> crate::Result<Self> {
        let php_version = require_non_empty(path, "php_version", &raw.php_version)?.to_string();
        validate_php_track_version(path, &name, &php_version)?;
        let php_source_url = parse_https_url(path, "php_source_url", raw.php_source_url)?;
        let php_source_sha256 = Sha256Digest::new(raw.php_source_sha256)
            .map_err(|error| invalid_identity(path, "php_source_sha256", error))?;

        Ok(Self {
            name,
            php_version,
            php_source_url,
            php_source_sha256,
        })
    }
}

impl ComposerRecipe {
    pub fn from_toml(path: &Utf8Path, content: &str) -> crate::Result<Self> {
        let raw: RawComposerRecipe =
            toml::from_str(content).map_err(|error| invalid(path, error))?;
        Self::from_raw(path, raw)
    }

    pub fn load(path: &Utf8Path) -> crate::Result<Self> {
        let content = read_to_string(path)?;
        Self::from_toml(path, &content)
    }

    fn from_raw(path: &Utf8Path, raw: RawComposerRecipe) -> crate::Result<Self> {
        let header = RecipeHeader::from_raw(
            path,
            raw.recipe,
            "Composer recipe",
            LegalFilePolicy::ExactStandard,
            &["composer"],
            &["any"],
        )?;

        let [raw_track] = raw
            .tracks
            .try_into()
            .map_err(|tracks: Vec<RawComposerTrack>| {
                invalid(
                    path,
                    format!(
                        "Composer recipe must contain exactly one track, got {}",
                        tracks.len()
                    ),
                )
            })?;
        let track = ComposerTrack::from_raw(path, raw_track)?;
        if track.name.as_str() != "2" {
            return Err(invalid(path, "Composer recipe track must be `2`"));
        }
        validate_default_track_exists(path, &header.default_track, std::iter::once(&track.name))?;

        Ok(Self { header, track })
    }
}

impl ComposerTrack {
    fn from_raw(path: &Utf8Path, raw: RawComposerTrack) -> crate::Result<Self> {
        let name =
            TrackName::new(raw.name).map_err(|error| invalid_identity(path, "track", error))?;
        let upstream_version =
            require_non_empty(path, "upstream_version", &raw.upstream_version)?.to_string();
        let source_url = parse_https_url(path, "source_url", raw.source_url)?;
        let source_sha256 = Sha256Digest::new(raw.source_sha256)
            .map_err(|error| invalid_identity(path, "source_sha256", error))?;

        Ok(Self {
            name,
            upstream_version,
            source_url,
            source_sha256,
        })
    }
}

pub(crate) struct RecipeArtifact<'a> {
    pub header: &'a RecipeHeader,
    pub resource: &'a str,
    pub track: &'a str,
    pub platform: ArtifactPlatform,
    pub upstream_version: String,
    pub source_url: &'a str,
    pub source_sha256: &'a str,
}

impl RecipeArtifact<'_> {
    pub fn version(&self) -> String {
        format!(
            "{}-{}",
            self.upstream_version, self.header.pv_build_revision
        )
    }

    fn env(&self, php: Option<(&PhpSettings, &PhpTrack)>) -> crate::Result<String> {
        let mut env = String::new();
        let mut set = |field: &str, value: &str| -> crate::Result<()> {
            let quoted = shell_quote_assignment_value(&self.header.path, field, value)?;
            env.push_str(&format!("PV_{}={quoted}\n", field.to_ascii_uppercase()));
            Ok(())
        };

        set("resource", self.resource)?;
        set("track", self.track)?;
        set("platform", self.platform.as_str())?;
        if let Some((_, track)) = php {
            set("php_version", &track.php_version)?;
        }
        set("upstream_version", &self.upstream_version)?;
        set("artifact_version", &self.version())?;
        set("source_url", self.source_url)?;
        set("source_sha256", self.source_sha256)?;
        if let Some((settings, track)) = php {
            if self.resource == "frankenphp" {
                set("php_source_url", &track.php_source_url)?;
                set("php_source_sha256", track.php_source_sha256.as_str())?;
            }
            set("rar_source_revision", &settings.rar_source_revision)?;
            set("rar_source_url", &settings.rar_source_url)?;
            set("rar_source_sha256", settings.rar_source_sha256.as_str())?;
            set("deployment_target", &settings.deployment_target)?;

            let default_extensions = settings.default_extensions.join(",");
            // Microsoft's ODBC driver hangs with the OpenSSL statically linked into PHP on Linux.
            let linux = matches!(
                self.platform,
                ArtifactPlatform::LinuxAmd64 | ArtifactPlatform::LinuxArm64
            );
            let optional_extensions = settings
                .optional_extensions
                .iter()
                .map(String::as_str)
                .filter(|extension| !(linux && matches!(*extension, "sqlsrv" | "pdo_sqlsrv")))
                .collect::<Vec<_>>()
                .join(",");
            set("default_extensions", &default_extensions)?;
            set("optional_extensions", &optional_extensions)?;
            set("build_extensions", &default_extensions)?;
            set(
                "expected_extensions",
                &settings.expected_extensions.join(","),
            )?;
        }
        set(
            "minimum_pv_version",
            self.header.minimum_pv_version.as_str(),
        )?;
        set("pv_build_revision", &self.header.pv_build_revision)?;
        Ok(env)
    }
}

impl BackingRecipe {
    pub(crate) fn artifact<'a>(
        &'a self,
        track: &'a BackingTrack,
        platform: ArtifactPlatform,
    ) -> crate::Result<RecipeArtifact<'a>> {
        let source = track.source_for_platform(&self.header.path, platform)?;
        Ok(RecipeArtifact {
            header: &self.header,
            resource: self.kind.resource_name(),
            track: track.name.as_str(),
            platform,
            upstream_version: track.upstream_version.clone(),
            source_url: &source.source_url,
            source_sha256: source.source_sha256.as_str(),
        })
    }
}

impl ComposerRecipe {
    pub(crate) fn artifact(&self) -> RecipeArtifact<'_> {
        RecipeArtifact {
            header: &self.header,
            resource: "composer",
            track: self.track.name.as_str(),
            platform: ArtifactPlatform::Any,
            upstream_version: self.track.upstream_version.clone(),
            source_url: &self.track.source_url,
            source_sha256: self.track.source_sha256.as_str(),
        }
    }
}

impl PhpRecipe {
    pub(crate) fn artifact<'a>(
        &'a self,
        resource: PhpRecipeResource,
        track: &'a PhpTrack,
        platform: ArtifactPlatform,
    ) -> RecipeArtifact<'a> {
        let (upstream_version, source_url, source_sha256) = match resource {
            PhpRecipeResource::Php => (
                track.php_version.clone(),
                &track.php_source_url,
                &track.php_source_sha256,
            ),
            PhpRecipeResource::Frankenphp => (
                format!(
                    "{}-frankenphp{}",
                    track.php_version, self.frankenphp.version
                ),
                &self.frankenphp.source_url,
                &self.frankenphp.source_sha256,
            ),
        };
        RecipeArtifact {
            header: &self.header,
            resource: resource.as_str(),
            track: track.name.as_str(),
            platform,
            upstream_version,
            source_url,
            source_sha256: source_sha256.as_str(),
        }
    }
}

pub fn backing_recipe_env(
    recipe: &Utf8Path,
    kind: BackingRecipeKind,
    resource: &str,
    track: &str,
    platform: &str,
) -> crate::Result<String> {
    let recipe = BackingRecipe::load(recipe, kind)?;
    let track = recipe
        .header
        .select("track", track, &recipe.tracks, |track| track.name.as_str())?;
    let platform = recipe.header.platform(platform)?;
    validate_request_value(
        &recipe.header.path,
        kind.recipe_kind(),
        "resource",
        resource,
        kind.resource_name(),
    )?;
    recipe.artifact(track, platform)?.env(None)
}

pub fn composer_recipe_env(
    composer: &Utf8Path,
    resource: &str,
    track: &str,
    platform: &str,
) -> crate::Result<String> {
    let recipe = ComposerRecipe::load(composer)?;
    let artifact = recipe.artifact();
    for (field, actual, expected) in [
        ("resource", resource, artifact.resource),
        ("track", track, artifact.track),
        ("platform", platform, artifact.platform.as_str()),
    ] {
        validate_request_value(composer, "Composer recipe", field, actual, expected)?;
    }
    artifact.env(None)
}

pub fn php_recipe_env(
    php: &Utf8Path,
    resource: &str,
    track: &str,
    platform: &str,
) -> crate::Result<String> {
    let recipe = PhpRecipe::load(php)?;
    let resource = validate_php_recipe_resource(php, resource)?;
    let track = recipe
        .header
        .select("track", track, &recipe.tracks, |track| track.name.as_str())?;
    let platform = recipe.header.platform(platform)?;
    recipe
        .artifact(resource, track, platform)
        .env(Some((&recipe.php, track)))
}

impl RecipeHeader {
    fn platform(&self, platform: &str) -> crate::Result<ArtifactPlatform> {
        self.select("platform", platform, &self.platforms, |value| {
            value.as_str()
        })
        .copied()
    }

    fn select<'a, T>(
        &self,
        field: &str,
        value: &str,
        options: &'a [T],
        name: impl Fn(&T) -> &str,
    ) -> crate::Result<&'a T> {
        options
            .iter()
            .find(|candidate| name(candidate) == value)
            .ok_or_else(|| {
                let expected = options.iter().map(name).collect::<BTreeSet<_>>();
                invalid(
                    &self.path,
                    format!(
                        "{} {field} must be one of {}, got `{value}`",
                        self.kind,
                        format_expected_values(&expected)
                    ),
                )
            })
    }
}

fn shell_quote_assignment_value(
    path: &Utf8Path,
    field: &str,
    value: &str,
) -> crate::Result<String> {
    if value.contains('\n') || value.contains('\r') {
        return Err(invalid(
            path,
            format!("{field} contains a line break and cannot be written to recipe env output"),
        ));
    }

    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

#[derive(Clone, Copy)]
pub(crate) enum PhpRecipeResource {
    Php,
    Frankenphp,
}

impl PhpRecipeResource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Php => "php",
            Self::Frankenphp => "frankenphp",
        }
    }
}

fn validate_php_recipe_resource(
    path: &Utf8Path,
    resource: &str,
) -> crate::Result<PhpRecipeResource> {
    match resource {
        "php" => Ok(PhpRecipeResource::Php),
        "frankenphp" => Ok(PhpRecipeResource::Frankenphp),
        _ => Err(invalid(
            path,
            format!("PHP recipe resource must be `php` or `frankenphp`, got `{resource}`"),
        )),
    }
}

fn validate_request_value(
    path: &Utf8Path,
    recipe_kind: &str,
    field: &str,
    actual: &str,
    expected: &str,
) -> crate::Result<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("{recipe_kind} {field} must be `{expected}`, got `{actual}`"),
        ))
    }
}

fn parse_names<T: Clone + Ord + Display>(
    path: &Utf8Path,
    kind: &str,
    values: impl IntoIterator<Item = String>,
    parse: impl Fn(String) -> Result<T, ResourcesError>,
) -> crate::Result<Vec<T>> {
    let mut seen = BTreeSet::new();
    let mut names = Vec::new();
    for value in values {
        let name = parse(value).map_err(|error| invalid_identity(path, kind, error))?;
        if !seen.insert(name.clone()) {
            return Err(invalid(path, format!("duplicate {kind} `{name}`")));
        }
        names.push(name);
    }
    Ok(names)
}

fn parse_backing_sources(
    path: &Utf8Path,
    platforms: &[ArtifactPlatform],
    raw: RawBackingTrack,
) -> crate::Result<Vec<BackingSource>> {
    match (raw.source_url, raw.source_sha256, raw.sources.is_empty()) {
        (Some(source_url), Some(source_sha256), true) => Ok(vec![BackingSource::common(
            path,
            source_url,
            source_sha256,
        )?]),
        (None, None, false) => {
            let mut sources = Vec::with_capacity(raw.sources.len());
            let mut seen = BTreeSet::new();
            for raw_source in raw.sources {
                let source = BackingSource::platform_specific(path, raw_source)?;
                let Some(platform) = source.platform else {
                    return Err(invalid(path, "backing source platform is required"));
                };
                if !platforms.contains(&platform) {
                    return Err(invalid(
                        path,
                        format!("sources.platform `{platform}` is not listed in recipe.platforms"),
                    ));
                }
                if !seen.insert(platform) {
                    return Err(invalid(
                        path,
                        format!("duplicate source for platform `{platform}`"),
                    ));
                }
                sources.push(source);
            }

            for platform in platforms {
                if !seen.contains(platform) {
                    return Err(invalid(
                        path,
                        format!("missing source for platform `{platform}`"),
                    ));
                }
            }

            Ok(sources)
        }
        (Some(_), None, _) | (None, Some(_), _) => Err(invalid(
            path,
            "source_url and source_sha256 must be provided together",
        )),
        (Some(_), Some(_), false) => Err(invalid(
            path,
            "track-level source_url/source_sha256 cannot be combined with sources",
        )),
        (None, None, true) => Err(invalid(
            path,
            "backing recipe track must define source_url/source_sha256 or sources",
        )),
    }
}

fn validate_exact_names<'a>(
    path: &Utf8Path,
    recipe_kind: &str,
    field: &str,
    actual: impl Iterator<Item = &'a str>,
    expected: &[&str],
) -> crate::Result<()> {
    let expected = expected.iter().copied().collect::<BTreeSet<_>>();
    if actual.collect::<BTreeSet<_>>() == expected {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!(
                "{recipe_kind} {field} must be exactly {}",
                format_expected_values(&expected)
            ),
        ))
    }
}

fn validate_default_track_exists<'a>(
    path: &Utf8Path,
    default_track: &TrackName,
    tracks: impl Iterator<Item = &'a TrackName>,
) -> crate::Result<()> {
    if tracks.into_iter().any(|track| track == default_track) {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("recipe.default_track `{default_track}` must exist in tracks"),
        ))
    }
}

fn validate_php_track_version(
    path: &Utf8Path,
    track: &TrackName,
    php_version: &str,
) -> crate::Result<()> {
    let parts = php_version.split('.').collect::<Vec<_>>();
    let [major, minor, patch] = parts.as_slice() else {
        return Err(invalid(
            path,
            format!(
                "php_version `{php_version}` must be major.minor.patch with numeric components"
            ),
        ));
    };
    if [major, minor, patch].iter().any(|component| {
        component.is_empty()
            || !component
                .chars()
                .all(|character| character.is_ascii_digit())
    }) {
        return Err(invalid(
            path,
            format!(
                "php_version `{php_version}` must be major.minor.patch with numeric components"
            ),
        ));
    }

    let expected_track = format!("{major}.{minor}");
    if track.as_str() == expected_track {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("PHP track `{track}` must match php_version prefix `{expected_track}`"),
        ))
    }
}

fn validate_deployment_target(path: &Utf8Path, value: &str) -> crate::Result<()> {
    if value == PHP_DEPLOYMENT_TARGET {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("deployment_target must be `{PHP_DEPLOYMENT_TARGET}`"),
        ))
    }
}

fn validate_expected_extensions(path: &Utf8Path, values: &[String]) -> crate::Result<()> {
    let actual: BTreeSet<&str> = values.iter().map(String::as_str).collect();
    let missing = REQUIRED_PHP_EXTENSIONS
        .iter()
        .copied()
        .filter(|extension| !actual.contains(extension))
        .collect::<Vec<_>>();

    if !missing.is_empty() {
        return Err(invalid(
            path,
            format!(
                "expected_extensions missing required extensions: {}",
                missing.join(", ")
            ),
        ));
    }

    let required = REQUIRED_PHP_EXTENSIONS
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let unexpected = actual
        .iter()
        .copied()
        .filter(|extension| !required.contains(extension))
        .collect::<Vec<_>>();
    if unexpected.is_empty() {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!(
                "expected_extensions contains unexpected extensions: {}",
                unexpected.join(", ")
            ),
        ))
    }
}

fn validate_build_extensions(
    path: &Utf8Path,
    build_extensions: &[String],
    expected_extensions: &[String],
) -> crate::Result<()> {
    if build_extensions.is_empty() {
        return Err(invalid(path, "php.default_extensions must not be empty"));
    }

    let expected: BTreeSet<&str> = expected_extensions.iter().map(String::as_str).collect();
    for extension in build_extensions {
        if !expected.contains(extension.as_str()) {
            return Err(invalid(
                path,
                format!(
                    "php.default_extensions contains extension `{extension}` outside expected_extensions"
                ),
            ));
        }
    }

    Ok(())
}

fn validate_extension_list(
    path: &Utf8Path,
    field: &str,
    extensions: &[String],
) -> crate::Result<()> {
    let mut seen = BTreeSet::new();
    for extension in extensions {
        let valid = !extension.is_empty()
            && extension
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid {
            return Err(invalid(
                path,
                format!("{field} contains invalid extension `{extension}`"),
            ));
        }
        if !seen.insert(extension.as_str()) {
            return Err(invalid(
                path,
                format!("{field} contains duplicate extension `{extension}`"),
            ));
        }
    }

    Ok(())
}

fn validate_extension_lists_do_not_overlap(
    path: &Utf8Path,
    left_field: &str,
    left: &[String],
    right_field: &str,
    right: &[String],
) -> crate::Result<()> {
    let left = left.iter().map(String::as_str).collect::<BTreeSet<_>>();
    for extension in right {
        if left.contains(extension.as_str()) {
            return Err(invalid(
                path,
                format!("{left_field} and {right_field} both contain extension `{extension}`"),
            ));
        }
    }

    Ok(())
}

fn parse_https_url(path: &Utf8Path, field: &str, value: String) -> crate::Result<String> {
    validate_https_url(field, &value).map_err(|reason| invalid(path, reason))?;
    Ok(value)
}

fn validate_relative_file_list(
    path: &Utf8Path,
    field: &str,
    values: &[String],
) -> crate::Result<()> {
    for value in values {
        if !relative_path_is_valid(value) {
            return Err(invalid(
                path,
                format!("{field} contains invalid relative path `{value}`"),
            ));
        }
    }

    Ok(())
}

fn validate_exact_file_list(
    path: &Utf8Path,
    field: &str,
    values: &[String],
    expected: &[&str],
) -> crate::Result<()> {
    if values
        .iter()
        .map(String::as_str)
        .eq(expected.iter().copied())
    {
        return Ok(());
    }

    Err(invalid(
        path,
        format!(
            "{field} must be exactly {}",
            expected
                .iter()
                .map(|value| format!("`{value}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ))
}

fn validate_required_file(
    path: &Utf8Path,
    field: &str,
    values: &[String],
    required: &str,
) -> crate::Result<()> {
    if values.iter().any(|value| value == required) {
        return Ok(());
    }

    Err(invalid(path, format!("{field} must include `{required}`")))
}

fn require_non_empty<'a>(path: &Utf8Path, field: &str, value: &'a str) -> crate::Result<&'a str> {
    if value.trim().is_empty() {
        Err(invalid(path, format!("{field} must not be empty")))
    } else {
        Ok(value)
    }
}

fn format_expected_values(values: &BTreeSet<&str>) -> String {
    values
        .iter()
        .map(|value| format!("`{value}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[expect(
    clippy::disallowed_methods,
    reason = "PV release tooling reads repository-local recipe metadata"
)]
fn read_to_string(path: &Utf8Path) -> crate::Result<String> {
    std::fs::read_to_string(path).map_err(|error| invalid(path, error))
}

fn invalid(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidRecipeMetadata {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

fn invalid_identity(path: &Utf8Path, field: &str, error: ResourcesError) -> crate::ReleaseError {
    crate::ReleaseError::InvalidRecipeMetadata {
        path: path.to_string(),
        reason: format!("invalid {field}: {error}"),
    }
}
