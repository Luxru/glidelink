use super::{Content, Deferred, Format, REMOTE_FORMAT};
use image::ImageEncoder;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_app_kit::{
    NSPasteboard, NSPasteboardContentsOptions, NSPasteboardItem, NSPasteboardItemDataProvider,
    NSPasteboardType, NSPasteboardTypeFileURL, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSObject, NSObjectProtocol, NSString, NSURL};
use std::io::Cursor;

define_class!(
    // NSObject has no additional subclassing requirements. The ivar is safe to
    // access from AppKit's callback thread.
    #[unsafe(super = NSObject)]
    #[thread_kind = AnyThread]
    #[ivars = Deferred]
    struct Provider;

    unsafe impl NSObjectProtocol for Provider {}

    unsafe impl NSPasteboardItemDataProvider for Provider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        fn provide(
            &self,
            _board: Option<&NSPasteboard>,
            item: &NSPasteboardItem,
            format: &NSPasteboardType,
        ) {
            autoreleasepool(|_| {
                if let Some(content) = self.ivars().read() {
                    if let Err(error) = set_data(item, format, &content) {
                        log::warn!("could not supply macOS clipboard data: {error}");
                    }
                }
            });
        }

        #[unsafe(method(pasteboardFinishedWithDataProvider:))]
        fn finished(&self, _board: &NSPasteboard) {
            self.ivars().cancel();
        }
    }
);

pub(super) fn revision() -> u64 {
    autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount() as u64)
}

pub(super) fn is_remote() -> bool {
    autoreleasepool(|_| {
        NSPasteboard::generalPasteboard()
            .types()
            .is_some_and(|types| types.containsObject(&NSString::from_str(REMOTE_FORMAT)))
    })
}

fn data_type(format: Format) -> &'static NSPasteboardType {
    // AppKit's exported constants are initialized by the system.
    unsafe {
        match format {
            Format::Text => NSPasteboardTypeString,
            Format::Image => NSPasteboardTypeTIFF,
        }
    }
}

fn set_data(
    item: &NSPasteboardItem,
    format: &NSPasteboardType,
    content: &Content,
) -> Result<(), String> {
    let ok = match content {
        Content::Text(text) => item.setString_forType(&NSString::from_str(text), format),
        Content::Image {
            width,
            height,
            rgba,
        } => {
            let mut tiff = Cursor::new(Vec::new());
            image::codecs::tiff::TiffEncoder::new(&mut tiff)
                .write_image(
                    rgba,
                    *width as u32,
                    *height as u32,
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|error| error.to_string())?;
            item.setData_forType(&NSData::with_bytes(tiff.get_ref()), format)
        }
        Content::Files(_) => return Err("invalid format for clipboard data provider".into()),
    };
    ok.then_some(())
        .ok_or_else(|| "macOS rejected clipboard data".into())
}

fn publish(
    board: &NSPasteboard,
    items: &[Retained<NSPasteboardItem>],
    expected_revision: u64,
) -> Result<Option<u64>, String> {
    let marker = NSString::from_str(REMOTE_FORMAT);
    let mut objects: Vec<&ProtocolObject<dyn NSPasteboardWriting>> =
        Vec::with_capacity(items.len());
    for item in items {
        if !item.setData_forType(&NSData::with_bytes(&[1]), &marker) {
            return Err("could not mark remote clipboard data".into());
        }
        objects.push(ProtocolObject::from_ref(&**item));
    }
    if board.changeCount() as u64 != expected_revision {
        return Ok(None);
    }
    board.prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
    if !board.writeObjects(&NSArray::from_slice(&objects)) {
        return Err("macOS rejected clipboard data".into());
    }
    Ok(Some(board.changeCount() as u64))
}

pub(super) fn write(
    board: &NSPasteboard,
    content: &Content,
    expected_revision: u64,
) -> Result<Option<u64>, String> {
    autoreleasepool(|_| {
        let items = match content {
            Content::Files(paths) => paths
                .iter()
                .map(|path| {
                    let path = path
                        .to_str()
                        .ok_or("invalid UTF-8 in clipboard file path")?;
                    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
                    let address = url.absoluteString().ok_or("invalid clipboard file URL")?;
                    let item = NSPasteboardItem::new();
                    if !item.setString_forType(&address, unsafe { NSPasteboardTypeFileURL }) {
                        return Err("macOS rejected clipboard file URL");
                    }
                    Ok(item)
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => {
                let item = NSPasteboardItem::new();
                let format = if matches!(content, Content::Text(_)) {
                    Format::Text
                } else {
                    Format::Image
                };
                set_data(&item, data_type(format), content)?;
                vec![item]
            }
        };
        publish(board, &items, expected_revision)
    })
}

pub(super) fn install_on_board(
    board: &NSPasteboard,
    format: Format,
    deferred: Deferred,
    expected_revision: u64,
) -> Result<Option<u64>, String> {
    let item = NSPasteboardItem::new();
    let provider: Retained<Provider> =
        unsafe { msg_send![super(Provider::alloc().set_ivars(deferred)), init] };
    if !item.setDataProvider_forTypes(
        ProtocolObject::from_ref(&*provider),
        &NSArray::from_slice(&[data_type(format)]),
    ) {
        return Err("macOS rejected clipboard data provider".into());
    }
    publish(board, &[item], expected_revision)
}

pub(super) fn write_general(
    content: &Content,
    expected_revision: u64,
) -> Result<Option<u64>, String> {
    autoreleasepool(|_| {
        write(
            &NSPasteboard::generalPasteboard(),
            content,
            expected_revision,
        )
    })
}

pub(super) fn install(
    format: Format,
    deferred: Deferred,
    expected_revision: u64,
) -> Result<Option<u64>, String> {
    // AppKit calls the data provider on the main run loop. The clipboard
    // worker remains free to fulfill the request while AppKit waits.
    autoreleasepool(|_| {
        install_on_board(
            &NSPasteboard::generalPasteboard(),
            format,
            deferred,
            expected_revision,
        )
    })
}
