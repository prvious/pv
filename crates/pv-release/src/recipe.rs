use crate::validation::{non_empty, validate_file_list, validate_https_url, validate_legal_files};
use camino::{Utf8Path, Utf8PathBuf};
use resources::php_extensions::valid_extension_name;
use resources::{
    ArtifactPlatform, BUILT_IN_PHP_EXTENSIONS, PvVersion, ResourceName, ResourcesError,
    Sha256Digest, TargetPlatform, TrackName,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;

const NATIVE_PLATFORMS: &[&str] = &["darwin-arm64", "darwin-amd64", "linux-amd64", "linux-arm64"];

const PHP_DEPLOYMENT_TARGET: &str = "13.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackingRecipeKind {
    resource: &'static str,
    pub(crate) label: &'static str,
}

// The flag name is also the resource key in the recipe. Fixture generation and
// single-recipe selection must use the same keys in the same order.
macro_rules! backing_recipes {
    ($($kind:ident: $name:ident => $label:literal),+ $(,)?) => {
        impl BackingRecipeKind {
            $(pub const $kind: Self = Self { resource: stringify!($name), label: $label };)+
        }

        #[derive(Debug, clap::Args)]
        pub(crate) struct BackingRecipes {
            $(#[arg(long)] $name: Option<Utf8PathBuf>,)+
        }

        impl BackingRecipes {
            pub(crate) fn paths(&self) -> impl Iterator<Item = (BackingRecipeKind, &Utf8Path)> {
                [$( (BackingRecipeKind::$kind, self.$name.as_deref()), )+]
                    .into_iter()
                    .filter_map(|(kind, path)| path.map(|path| (kind, path)))
            }
        }
    };
}

backing_recipes! {
    REDIS: redis => "Redis recipe",
    MYSQL: mysql => "MySQL recipe",
    POSTGRES: postgres => "Postgres recipe",
    MAILPIT: mailpit => "Mailpit recipe",
    CADDY: caddy => "Caddy recipe",
    RUSTFS: rustfs => "RustFS recipe",
}

#[derive(Clone, Debug)]
pub struct BackingRecipe {
    resource: &'static str,
    pub(crate) header: RecipeHeader,
    pub(crate) payload_paths: Vec<String>,
    pub(crate) tracks: Vec<BackingTrack>,
}

#[derive(Clone, Debug)]
pub(crate) struct BackingTrack {
    name: TrackName,
    upstream_version: String,
    sources: BTreeMap<ArtifactPlatform, RecipeSource>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecipeSource {
    pub url: String,
    pub sha256: Sha256Digest,
}

impl RecipeSource {
    fn parse(path: &Utf8Path, prefix: &str, url: String, sha256: String) -> crate::Result<Self> {
        validate_https_url(&format!("{prefix}source_url"), &url)
            .map_err(|reason| invalid(path, reason))?;
        let sha256 = Sha256Digest::new(sha256)
            .map_err(|error| invalid_identity(path, &format!("{prefix}source_sha256"), error))?;
        Ok(Self { url, sha256 })
    }
}

#[derive(Clone, Debug)]
pub struct PhpRecipe {
    pub(crate) header: RecipeHeader,
    php: PhpSettings,
    frankenphp_version: String,
    frankenphp: RecipeSource,
    pub(crate) tracks: Vec<RecipeTrack>,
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
    default_extensions: Vec<String>,
    optional_extensions: Vec<String>,
    expected_extensions: Vec<String>,
    rar_source_revision: String,
    rar: RecipeSource,
}

#[derive(Clone, Debug)]
pub(crate) struct RecipeTrack {
    name: TrackName,
    upstream_version: String,
    source: RecipeSource,
}

#[derive(Clone, Debug)]
pub struct ComposerRecipe {
    pub(crate) header: RecipeHeader,
    track: RecipeTrack,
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

impl BackingRecipe {
    pub fn load(path: &Utf8Path, kind: BackingRecipeKind) -> crate::Result<Self> {
        Self::from_toml(path, kind, &read_to_string(path)?)
    }

    pub fn from_toml(
        path: &Utf8Path,
        kind: BackingRecipeKind,
        content: &str,
    ) -> crate::Result<Self> {
        let raw: RawBackingRecipe =
            toml::from_str(content).map_err(|error| invalid(path, error))?;
        let header = RecipeHeader::from_raw(
            path,
            raw.recipe,
            kind.label,
            LegalFilePolicy::StandardPlusAdditional,
            &[kind.resource],
            NATIVE_PLATFORMS,
        )?;

        if raw.artifact.payload_paths.is_empty() {
            return Err(invalid(path, "artifact.payload_paths must not be empty"));
        }
        validate_file_list("artifact.payload_paths", &raw.artifact.payload_paths)
            .map_err(|reason| invalid(path, reason))?;
        let tracks = header.parse_tracks(
            raw.tracks,
            |track| track.name.clone(),
            |name, track| BackingTrack::from_raw(path, name, &header.platforms, track),
        )?;

        Ok(Self {
            resource: kind.resource,
            header,
            payload_paths: raw.artifact.payload_paths,
            tracks,
        })
    }
}

impl BackingTrack {
    fn from_raw(
        path: &Utf8Path,
        name: TrackName,
        platforms: &[ArtifactPlatform],
        raw: RawBackingTrack,
    ) -> crate::Result<Self> {
        let upstream_version = non_empty("upstream_version", raw.upstream_version)
            .map_err(|reason| invalid(path, reason))?;
        let sources = match (raw.source_url, raw.source_sha256, raw.sources.is_empty()) {
            (Some(url), Some(sha256), true) => {
                let source = RecipeSource::parse(path, "", url, sha256)?;
                Ok(platforms
                    .iter()
                    .map(|&platform| (platform, source.clone()))
                    .collect())
            }
            (None, None, false) => {
                let mut sources = BTreeMap::new();
                for raw in raw.sources {
                    let platform = ArtifactPlatform::new(&raw.platform)
                        .map_err(|error| invalid_identity(path, "sources.platform", error))?;
                    let source =
                        RecipeSource::parse(path, "sources.", raw.source_url, raw.source_sha256)?;
                    if !platforms.contains(&platform) {
                        return Err(invalid(
                            path,
                            format!(
                                "sources.platform `{platform}` is not listed in recipe.platforms"
                            ),
                        ));
                    }
                    if sources.insert(platform, source).is_some() {
                        return Err(invalid(
                            path,
                            format!("duplicate source for platform `{platform}`"),
                        ));
                    }
                }

                for platform in platforms {
                    if !sources.contains_key(platform) {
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
        }?;

        Ok(Self {
            name,
            upstream_version,
            sources,
        })
    }
}

impl PhpRecipe {
    pub fn load(path: &Utf8Path) -> crate::Result<Self> {
        Self::from_toml(path, &read_to_string(path)?)
    }

    pub fn default_extensions(&self) -> &[String] {
        &self.php.default_extensions
    }

    pub fn expected_extensions(&self) -> &[String] {
        &self.php.expected_extensions
    }

    pub fn from_toml(path: &Utf8Path, content: &str) -> crate::Result<Self> {
        let raw: RawPhpRecipe = toml::from_str(content).map_err(|error| invalid(path, error))?;
        let header = RecipeHeader::from_raw(
            path,
            raw.recipe,
            "PHP recipe",
            LegalFilePolicy::ExactStandard,
            &["frankenphp", "php"],
            NATIVE_PLATFORMS,
        )?;

        let php = PhpSettings::from_raw(path, raw.php)?;
        let frankenphp_version = non_empty("frankenphp.version", raw.frankenphp.version)
            .map_err(|reason| invalid(path, reason))?;
        let frankenphp = RecipeSource::parse(
            path,
            "frankenphp.",
            raw.frankenphp.source_url,
            raw.frankenphp.source_sha256,
        )?;
        let tracks = header.parse_tracks(
            raw.tracks,
            |track| track.name.clone(),
            |name, track| {
                let upstream_version = non_empty("php_version", track.php_version)
                    .map_err(|reason| invalid(path, reason))?;
                validate_php_track_version(path, &name, &upstream_version)?;
                let source = RecipeSource::parse(
                    path,
                    "php_",
                    track.php_source_url,
                    track.php_source_sha256,
                )?;
                Ok(RecipeTrack {
                    name,
                    upstream_version,
                    source,
                })
            },
        )?;

        Ok(Self {
            header,
            php,
            frankenphp_version,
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
        let pv_build_revision = non_empty("pv_build_revision", raw.pv_build_revision)
            .map_err(|reason| invalid(path, reason))?;
        validate_legal_files(&raw.license_files, &raw.notice_files)
            .map_err(|reason| invalid(path, reason))?;
        for (field, files, required) in [
            ("license_files", &raw.license_files, "LICENSE"),
            ("notice_files", &raw.notice_files, "NOTICE"),
        ] {
            match legal_file_policy {
                LegalFilePolicy::ExactStandard if files != &[required] => {
                    return Err(invalid(
                        path,
                        format!("{field} must be exactly `{required}`"),
                    ));
                }
                LegalFilePolicy::StandardPlusAdditional
                    if !files.iter().any(|file| file == required) =>
                {
                    return Err(invalid(path, format!("{field} must include `{required}`")));
                }
                _ => {}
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
        if raw.deployment_target != PHP_DEPLOYMENT_TARGET {
            return Err(invalid(
                path,
                format!("deployment_target must be `{PHP_DEPLOYMENT_TARGET}`"),
            ));
        }
        validate_expected_extensions(path, &raw.expected_extensions)?;
        let defaults = extension_names(path, "php.default_extensions", &raw.default_extensions)?;
        if defaults.is_empty() {
            return Err(invalid(path, "php.default_extensions must not be empty"));
        }
        for extension in &raw.default_extensions {
            if !BUILT_IN_PHP_EXTENSIONS.contains(&extension.as_str()) {
                return Err(invalid(
                    path,
                    format!(
                        "php.default_extensions contains extension `{extension}` outside expected_extensions"
                    ),
                ));
            }
        }
        extension_names(path, "php.optional_extensions", &raw.optional_extensions)?;
        for extension in &raw.optional_extensions {
            if defaults.contains(extension.as_str()) {
                return Err(invalid(
                    path,
                    format!(
                        "php.default_extensions and php.optional_extensions both contain extension `{extension}`"
                    ),
                ));
            }
        }
        let rar_source_revision = non_empty("php.rar_source_revision", raw.rar_source_revision)
            .map_err(|reason| invalid(path, reason))?;
        let rar = RecipeSource::parse(path, "php.rar_", raw.rar_source_url, raw.rar_source_sha256)?;
        Ok(Self {
            default_extensions: raw.default_extensions,
            optional_extensions: raw.optional_extensions,
            expected_extensions: raw.expected_extensions,
            rar_source_revision,
            rar,
        })
    }
}

impl ComposerRecipe {
    pub fn load(path: &Utf8Path) -> crate::Result<Self> {
        Self::from_toml(path, &read_to_string(path)?)
    }

    pub fn from_toml(path: &Utf8Path, content: &str) -> crate::Result<Self> {
        let raw: RawComposerRecipe =
            toml::from_str(content).map_err(|error| invalid(path, error))?;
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
        let name = TrackName::new(raw_track.name)
            .map_err(|error| invalid_identity(path, "track", error))?;
        let upstream_version = non_empty("upstream_version", raw_track.upstream_version)
            .map_err(|reason| invalid(path, reason))?;
        let source = RecipeSource::parse(path, "", raw_track.source_url, raw_track.source_sha256)?;
        let track = RecipeTrack {
            name,
            upstream_version,
            source,
        };
        if track.name.as_str() != "2" {
            return Err(invalid(path, "Composer recipe track must be `2`"));
        }
        if header.default_track != track.name {
            return Err(header.missing_default_track());
        }

        Ok(Self { header, track })
    }
}

pub(crate) struct RecipeArtifact<'a> {
    pub header: &'a RecipeHeader,
    pub resource: &'a str,
    pub track: &'a str,
    pub platform: ArtifactPlatform,
    pub upstream_version: String,
    pub source: &'a RecipeSource,
}

impl RecipeArtifact<'_> {
    pub fn version(&self) -> String {
        format!(
            "{}-{}",
            self.upstream_version, self.header.pv_build_revision
        )
    }

    fn env(&self, php: Option<(&PhpSettings, &RecipeTrack)>) -> crate::Result<String> {
        let mut env = String::new();
        let mut set = |field: &str, value: &str| -> crate::Result<()> {
            if value.contains(['\n', '\r']) {
                return Err(invalid(
                    &self.header.path,
                    format!(
                        "{field} contains a line break and cannot be written to recipe env output"
                    ),
                ));
            }
            let key = field.to_ascii_uppercase();
            let escaped = value.replace('\'', "'\\''");
            env.push_str(&format!("PV_{key}='{escaped}'\n"));
            Ok(())
        };

        set("resource", self.resource)?;
        set("track", self.track)?;
        set("platform", self.platform.as_str())?;
        if let Some((_, track)) = php {
            set("php_version", &track.upstream_version)?;
        }
        set("upstream_version", &self.upstream_version)?;
        set("artifact_version", &self.version())?;
        set("source_url", &self.source.url)?;
        set("source_sha256", self.source.sha256.as_str())?;
        if let Some((settings, track)) = php {
            if self.resource == "frankenphp" {
                set("php_source_url", &track.source.url)?;
                set("php_source_sha256", track.source.sha256.as_str())?;
            }
            set("rar_source_revision", &settings.rar_source_revision)?;
            set("rar_source_url", &settings.rar.url)?;
            set("rar_source_sha256", settings.rar.sha256.as_str())?;
            set("deployment_target", PHP_DEPLOYMENT_TARGET)?;

            let default_extensions = settings.default_extensions.join(",");
            // Microsoft's ODBC driver hangs with the OpenSSL statically linked into PHP on Linux.
            let linux = matches!(
                self.platform,
                ArtifactPlatform::Native(TargetPlatform::LinuxAmd64 | TargetPlatform::LinuxArm64)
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
    ) -> RecipeArtifact<'a> {
        let source = track
            .sources
            .get(&platform)
            .expect("validated recipes cover every declared platform");
        RecipeArtifact {
            header: &self.header,
            resource: self.resource,
            track: track.name.as_str(),
            platform,
            upstream_version: track.upstream_version.clone(),
            source,
        }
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
            source: &self.track.source,
        }
    }
}

impl PhpRecipe {
    pub(crate) fn artifact<'a>(
        &'a self,
        resource: PhpRecipeResource,
        track: &'a RecipeTrack,
        platform: ArtifactPlatform,
    ) -> RecipeArtifact<'a> {
        let (resource, upstream_version, source) = match resource {
            PhpRecipeResource::Php => ("php", track.upstream_version.clone(), &track.source),
            PhpRecipeResource::Frankenphp => (
                "frankenphp",
                format!(
                    "{}-frankenphp{}",
                    track.upstream_version, self.frankenphp_version
                ),
                &self.frankenphp,
            ),
        };
        RecipeArtifact {
            header: &self.header,
            resource,
            track: track.name.as_str(),
            platform,
            upstream_version,
            source,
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
    recipe
        .header
        .require_value("resource", resource, recipe.resource)?;
    recipe.artifact(track, platform).env(None)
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
        recipe.header.require_value(field, actual, expected)?;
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
    let resource = match resource {
        "php" => PhpRecipeResource::Php,
        "frankenphp" => PhpRecipeResource::Frankenphp,
        _ => {
            return Err(invalid(
                php,
                format!("PHP recipe resource must be `php` or `frankenphp`, got `{resource}`"),
            ));
        }
    };
    let track = recipe
        .header
        .select("track", track, &recipe.tracks, |track| track.name.as_str())?;
    let platform = recipe.header.platform(platform)?;
    recipe
        .artifact(resource, track, platform)
        .env(Some((&recipe.php, track)))
}

impl RecipeHeader {
    fn parse_tracks<Raw, Track>(
        &self,
        raw: Vec<Raw>,
        name: impl Fn(&Raw) -> String,
        parse: impl Fn(TrackName, Raw) -> crate::Result<Track>,
    ) -> crate::Result<Vec<Track>> {
        // Report duplicate or invalid names before source errors, and a missing default last.
        let names = parse_names(&self.path, "track", raw.iter().map(name), TrackName::new)?;
        let has_default = names.contains(&self.default_track);
        let tracks = names
            .into_iter()
            .zip(raw)
            .map(|(name, raw)| parse(name, raw))
            .collect::<crate::Result<_>>()?;
        if !has_default {
            return Err(self.missing_default_track());
        }
        Ok(tracks)
    }

    fn missing_default_track(&self) -> crate::ReleaseError {
        invalid(
            &self.path,
            format!(
                "recipe.default_track `{}` must exist in tracks",
                self.default_track
            ),
        )
    }

    fn require_value(&self, field: &str, actual: &str, expected: &str) -> crate::Result<()> {
        if actual != expected {
            return Err(invalid(
                &self.path,
                format!("{} {field} must be `{expected}`, got `{actual}`", self.kind),
            ));
        }
        Ok(())
    }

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
                invalid(
                    &self.path,
                    format!(
                        "{} {field} must be one of {}, got `{value}`",
                        self.kind,
                        format_expected_values(options.iter().map(name))
                    ),
                )
            })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PhpRecipeResource {
    Php,
    Frankenphp,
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

fn validate_exact_names<'a>(
    path: &Utf8Path,
    recipe_kind: &str,
    field: &str,
    mut actual: impl ExactSizeIterator<Item = &'a str>,
    expected: &[&str],
) -> crate::Result<()> {
    // parse_names has already rejected duplicates.
    if actual.len() == expected.len() && actual.all(|name| expected.contains(&name)) {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!(
                "{recipe_kind} {field} must be exactly {}",
                format_expected_values(expected.iter().copied())
            ),
        ))
    }
}

fn validate_php_track_version(
    path: &Utf8Path,
    track: &TrackName,
    php_version: &str,
) -> crate::Result<()> {
    let malformed = || {
        invalid(
            path,
            format!(
                "php_version `{php_version}` must be major.minor.patch with numeric components"
            ),
        )
    };
    let (expected_track, patch) = php_version.rsplit_once('.').ok_or_else(malformed)?;
    let (major, minor) = expected_track.split_once('.').ok_or_else(malformed)?;
    for part in [major, minor, patch] {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(malformed());
        }
    }
    if track.as_str() == expected_track {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("PHP track `{track}` must match php_version prefix `{expected_track}`"),
        ))
    }
}

fn validate_expected_extensions(path: &Utf8Path, values: &[String]) -> crate::Result<()> {
    let mut unexpected: BTreeSet<_> = values.iter().map(String::as_str).collect();
    let missing = BUILT_IN_PHP_EXTENSIONS
        .iter()
        .copied()
        .filter(|extension| !unexpected.remove(extension))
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

    if unexpected.is_empty() {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!(
                "expected_extensions contains unexpected extensions: {}",
                unexpected.into_iter().collect::<Vec<_>>().join(", ")
            ),
        ))
    }
}

fn extension_names<'a>(
    path: &Utf8Path,
    field: &str,
    extensions: &'a [String],
) -> crate::Result<BTreeSet<&'a str>> {
    let mut seen = BTreeSet::new();
    for extension in extensions {
        if !valid_extension_name(extension) {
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

    Ok(seen)
}

fn format_expected_values<'a>(values: impl Iterator<Item = &'a str>) -> String {
    values
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|value| format!("`{value}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_to_string(path: &Utf8Path) -> crate::Result<String> {
    pv_fs::read_to_string(path).map_err(|error| invalid(path, error.source))
}

fn invalid(path: &Utf8Path, reason: impl ToString) -> crate::ReleaseError {
    crate::ReleaseError::InvalidRecipeMetadata {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

fn invalid_identity(path: &Utf8Path, field: &str, error: ResourcesError) -> crate::ReleaseError {
    invalid(path, format!("invalid {field}: {error}"))
}
