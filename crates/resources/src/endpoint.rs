use state::ReleaseChannel;

pub fn default_artifact_manifest_url() -> &'static str {
    artifact_manifest_url(ReleaseChannel::Stable)
}

pub fn artifact_manifest_url(channel: ReleaseChannel) -> &'static str {
    match channel {
        ReleaseChannel::Stable => "https://blob.pv.prvious.dev/channels/stable/resources.json",
        ReleaseChannel::Beta => "https://blob.pv.prvious.dev/channels/beta/resources.json",
    }
}

pub fn app_manifest_url(channel: ReleaseChannel) -> &'static str {
    match channel {
        ReleaseChannel::Stable => "https://blob.pv.prvious.dev/channels/stable/app.json",
        ReleaseChannel::Beta => "https://blob.pv.prvious.dev/channels/beta/app.json",
    }
}
