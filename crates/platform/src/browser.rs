use crate::PlatformError;

pub fn open_url(url: &str) -> Result<(), PlatformError> {
    webbrowser::open(url).map_err(PlatformError::BrowserOpen)
}
