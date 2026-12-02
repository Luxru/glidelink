// Run with RX_SWITCH_NATIVE_CLIPBOARD_TEST=1 in a macOS GUI session.
// This target owns the main run loop, which libtest uses to manage its workers.
#![cfg_attr(target_os = "macos", allow(dead_code))]

#[cfg(target_os = "macos")]
#[allow(unused_imports)]
#[path = "../src/clipboard/content.rs"]
mod content;
#[cfg(target_os = "macos")]
#[allow(unused_imports)]
#[path = "../src/clipboard/deferred.rs"]
mod deferred;
#[cfg(target_os = "macos")]
#[path = "../src/clipboard/native/macos.rs"]
mod macos;

#[cfg(target_os = "macos")]
use content::Content;
#[cfg(target_os = "macos")]
use deferred::{Completion, Deferred, Format};
#[cfg(target_os = "macos")]
const REMOTE_FORMAT: &str = "io.rx-switch.clipboard.remote";

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString, NSPasteboardTypeTIFF};
    use objc2_foundation::NSString;
    use std::ffi::c_void;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
        static kCFRunLoopDefaultMode: *const c_void;
    }

    if std::env::var_os("RX_SWITCH_NATIVE_CLIPBOARD_TEST").is_none() {
        return;
    }

    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--read") {
        let name = args.next().unwrap();
        let format = args.next().unwrap();
        let board = NSPasteboard::pasteboardWithName(&NSString::from_str(&name));
        match format.as_str() {
            "text" => {
                assert_eq!(
                    board
                        .stringForType(unsafe { NSPasteboardTypeString })
                        .unwrap()
                        .to_string(),
                    "clipboard from another process"
                );
            }
            "image" => {
                let data = board.dataForType(unsafe { NSPasteboardTypeTIFF }).unwrap();
                let rgba =
                    image::load_from_memory_with_format(&data.to_vec(), image::ImageFormat::Tiff)
                        .unwrap()
                        .into_rgba8();
                assert_eq!(rgba.dimensions(), (1, 1));
                assert_eq!(rgba.into_raw(), [21, 76, 234, 255]);
            }
            "text-timeout" => {
                assert!(board
                    .stringForType(unsafe { NSPasteboardTypeString })
                    .is_none());
            }
            _ => unreachable!(),
        }
        return;
    }

    fn read_from_child(board_name: &str, label: &str) {
        let mut reader = Command::new(std::env::current_exe().unwrap())
            .args(["--read", board_name, label])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = reader.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "native clipboard reader failed for {label}"
                );
                break;
            }
            if Instant::now() >= deadline {
                let _ = reader.kill();
                let _ = reader.wait();
                panic!("native clipboard reader timed out for {label}");
            }
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.02, 0) };
        }
    }

    for (label, format, content) in [
        (
            "text",
            Format::Text,
            Content::Text("clipboard from another process".into()),
        ),
        (
            "text-timeout",
            Format::Text,
            Content::Text("clipboard from another process".into()),
        ),
        (
            "image",
            Format::Image,
            Content::Image {
                width: 1,
                height: 1,
                rgba: vec![21, 76, 234, 255],
            },
        ),
    ] {
        autoreleasepool(|_| {
            let board = NSPasteboard::pasteboardWithUniqueName();
            let board_name = board.name().to_string();
            let deferred = Deferred::new(Instant::now());
            let (read_finished, allow_completion) = mpsc::channel();
            let worker = thread::spawn({
                let name = board_name.clone();
                let deferred = deferred.clone();
                move || {
                    autoreleasepool(|_| {
                        let board = NSPasteboard::pasteboardWithName(&NSString::from_str(&name));
                        let revision = macos::install_on_board(
                            &board,
                            format,
                            deferred.clone(),
                            board.changeCount() as u64,
                        )
                        .unwrap()
                        .unwrap();
                        let deadline = Instant::now() + Duration::from_secs(4);
                        while !deferred.requested() {
                            assert!(Instant::now() < deadline, "AppKit did not request {label}");
                            thread::sleep(Duration::from_millis(2));
                        }
                        assert_eq!(board.changeCount() as u64, revision);
                        if label == "text-timeout" {
                            allow_completion
                                .recv_timeout(Duration::from_secs(5))
                                .unwrap();
                        }
                        match deferred.fulfill(content) {
                            Completion::Cached if label != "text-timeout" => {}
                            Completion::Publish(content) if label == "text-timeout" => {
                                assert!(macos::write(&board, &content, revision)
                                    .unwrap()
                                    .is_some());
                            }
                            _ => panic!("unexpected clipboard completion for {label}"),
                        }
                    })
                }
            });
            let marker = NSString::from_str(REMOTE_FORMAT);
            let deadline = Instant::now() + Duration::from_secs(5);
            while board
                .availableTypeFromArray(&objc2_foundation::NSArray::from_slice(&[&*marker]))
                .is_none()
            {
                assert!(
                    Instant::now() < deadline,
                    "clipboard format was not published"
                );
                thread::sleep(Duration::from_millis(2));
            }
            assert!(!deferred.requested());
            read_from_child(&board_name, label);
            if label == "text-timeout" {
                read_finished.send(()).unwrap();
            }
            worker.join().unwrap();
            if label == "text-timeout" {
                read_from_child(&board_name, "text");
            }
            board.clearContents();
            let _: () = unsafe { objc2::msg_send![&*board, releaseGlobally] };
            println!("macOS cross-process clipboard {label}: passed");
        });
    }

    autoreleasepool(|_| {
        let board = NSPasteboard::pasteboardWithUniqueName();
        let previous = board.changeCount() as u64;
        let native = NSString::from_str("new local copy");
        board.clearContents();
        assert!(board.setString_forType(&native, unsafe { NSPasteboardTypeString }));
        assert_eq!(
            macos::write(&board, &Content::Text("old remote copy".into()), previous).unwrap(),
            None
        );
        assert_eq!(
            board
                .stringForType(unsafe { NSPasteboardTypeString })
                .unwrap()
                .to_string(),
            "new local copy"
        );
        let remote = tempfile::tempdir().unwrap();
        let path = remote.path().join("空目录");
        std::fs::create_dir(&path).unwrap();
        assert!(macos::write(
            &board,
            &Content::Files(vec![path.clone()]),
            board.changeCount() as u64,
        )
        .unwrap()
        .is_some());
        let file_url = board
            .stringForType(unsafe { objc2_app_kit::NSPasteboardTypeFileURL })
            .unwrap();
        let url = objc2_foundation::NSURL::URLWithString(&file_url).unwrap();
        assert_eq!(std::path::Path::new(&url.path().unwrap().to_string()), path);
        let _: () = unsafe { objc2::msg_send![&*board, releaseGlobally] };
    });
    println!("macOS clipboard stale revision and file URL: passed");
}
