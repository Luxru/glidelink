use super::content::Content;
use std::borrow::Cow;

pub(super) trait Backend {
    fn revision(&self) -> u64;
    fn read(&mut self) -> Result<Option<Content>, String>;
    fn write(&mut self, content: &Content) -> Result<(), String>;
}

pub(super) struct Native(arboard::Clipboard);

impl Native {
    pub fn new() -> Result<Self, String> {
        arboard::Clipboard::new()
            .map(Self)
            .map_err(|e| e.to_string())
    }
}

impl Backend for Native {
    fn revision(&self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            use objc2::{class, msg_send, runtime::AnyObject};
            objc2::rc::autoreleasepool(|_| unsafe {
                let board: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
                let count: isize = msg_send![board, changeCount];
                count as u64
            })
        }
        #[cfg(windows)]
        {
            unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() as u64 }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            crate::net::protocol::now_ms() / 250
        }
    }

    fn read(&mut self) -> Result<Option<Content>, String> {
        // File paths take precedence over Finder's image previews and text.
        match self.0.get().file_list() {
            Ok(paths) if !paths.is_empty() => return Ok(Some(Content::Files(paths))),
            Err(error @ arboard::Error::ClipboardOccupied) => return Err(error.to_string()),
            _ => {}
        }
        match self.0.get_image() {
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
        match self.0.get_text() {
            Ok(text) => Ok(Some(Content::Text(text))),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn write(&mut self, content: &Content) -> Result<(), String> {
        match content {
            Content::Text(text) => self.0.set_text(text),
            Content::Image {
                width,
                height,
                rgba,
            } => self.0.set_image(arboard::ImageData {
                width: *width,
                height: *height,
                bytes: Cow::Borrowed(rgba),
            }),
            Content::Files(paths) => self.0.set().file_list(paths),
        }
        .map_err(|e| e.to_string())
    }
}
