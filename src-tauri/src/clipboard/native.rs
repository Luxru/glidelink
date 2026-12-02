use super::content::Content;
use super::deferred::{Deferred, Format};
#[cfg(not(any(target_os = "macos", windows)))]
use std::borrow::Cow;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(any(target_os = "macos", windows))]
const REMOTE_FORMAT: &str = "io.rx-switch.clipboard.remote";

pub(super) trait Backend {
    fn revision(&self) -> u64;
    fn read(&mut self) -> Result<Option<Content>, String>;
    fn is_remote(&self) -> bool;
    fn write(&mut self, content: &Content, expected_revision: u64) -> Result<Option<u64>, String>;
    fn install(
        &mut self,
        format: Format,
        data: Deferred,
        expected_revision: u64,
    ) -> Result<Option<u64>, String>;
}

pub(super) struct Native {
    clipboard: arboard::Clipboard,
    #[cfg(windows)]
    publisher: Option<windows::Publisher>,
}

impl Native {
    pub fn new() -> Result<Self, String> {
        arboard::Clipboard::new()
            .map(|clipboard| Self {
                clipboard,
                #[cfg(windows)]
                publisher: None,
            })
            .map_err(|e| e.to_string())
    }
}

impl Backend for Native {
    fn revision(&self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            macos::revision()
        }
        #[cfg(windows)]
        {
            windows::revision()
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            crate::net::protocol::now_ms() / 250
        }
    }

    fn is_remote(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            macos::is_remote()
        }
        #[cfg(windows)]
        {
            windows::is_remote()
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            false
        }
    }

    fn read(&mut self) -> Result<Option<Content>, String> {
        // File paths take precedence over Finder's image previews and text.
        match self.clipboard.get().file_list() {
            Ok(paths) if !paths.is_empty() => return Ok(Some(Content::Files(paths))),
            Err(error @ arboard::Error::ClipboardOccupied) => return Err(error.to_string()),
            _ => {}
        }
        match self.clipboard.get_image() {
            Ok(image) => {
                return Ok(Some(Content::Image {
                    width: image.width,
                    height: image.height,
                    rgba: image.bytes.into_owned(),
                }))
            }
            Err(error @ arboard::Error::ClipboardOccupied) => return Err(error.to_string()),
            _ => {}
        }
        match self.clipboard.get_text() {
            Ok(text) => Ok(Some(Content::Text(text))),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn write(&mut self, content: &Content, expected_revision: u64) -> Result<Option<u64>, String> {
        #[cfg(windows)]
        {
            self.publisher()?.write(content, expected_revision)
        }
        #[cfg(target_os = "macos")]
        {
            macos::write_general(content, expected_revision)
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            if self.revision() != expected_revision {
                return Ok(None);
            }
            match content {
                Content::Text(text) => self.clipboard.set_text(text),
                Content::Image {
                    width,
                    height,
                    rgba,
                } => self.clipboard.set_image(arboard::ImageData {
                    width: *width,
                    height: *height,
                    bytes: Cow::Borrowed(rgba),
                }),
                Content::Files(paths) => self.clipboard.set().file_list(paths),
            }
            .map_err(|error| error.to_string())?;
            Ok(Some(self.revision()))
        }
    }

    fn install(
        &mut self,
        format: Format,
        data: Deferred,
        expected_revision: u64,
    ) -> Result<Option<u64>, String> {
        #[cfg(windows)]
        {
            self.publisher()?.install(format, data, expected_revision)
        }
        #[cfg(target_os = "macos")]
        {
            macos::install(format, data, expected_revision)
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = (format, data, expected_revision);
            Err("system clipboard does not support on-demand data".into())
        }
    }
}

#[cfg(windows)]
use windows::Publisher;

#[cfg(windows)]
impl Native {
    fn publisher(&mut self) -> Result<&Publisher, String> {
        if self.publisher.is_none() {
            self.publisher = Some(Publisher::new()?);
        }
        Ok(self.publisher.as_ref().unwrap())
    }
}
