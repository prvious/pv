use crate::{PlatformError, Result};

pub fn open_url(url: &str) -> Result<()> {
    webbrowser::open(url).map_err(PlatformError::BrowserOpen)
}
