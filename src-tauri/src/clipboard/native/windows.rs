use super::{Content, Deferred, Format, REMOTE_FORMAT};
use std::cell::RefCell;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, SetLastError, HGLOBAL, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardOwner, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, HWND_MESSAGE, MSG, WM_APP, WM_DESTROYCLIPBOARD,
    WM_RENDERALLFORMATS, WM_RENDERFORMAT, WNDCLASSW,
};

const TEXT: u32 = 13; // CF_UNICODETEXT
const IMAGE: u32 = 17; // CF_DIBV5
const FILES: u32 = 15; // CF_HDROP
const PUBLISH: u32 = WM_APP + 1;
const STOP: u32 = WM_APP + 2;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register(name: &str) -> u32 {
    unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) }
}

fn marker() -> u32 {
    static FORMAT: OnceLock<u32> = OnceLock::new();
    *FORMAT.get_or_init(|| register(REMOTE_FORMAT))
}

pub(super) fn revision() -> u64 {
    unsafe { GetClipboardSequenceNumber() as u64 }
}

pub(super) fn is_remote() -> bool {
    let marker = marker();
    marker != 0 && unsafe { IsClipboardFormatAvailable(marker) != 0 }
}

fn os_error() -> String {
    std::io::Error::last_os_error().to_string()
}

struct Memory(HGLOBAL);

impl Memory {
    fn allocate(bytes: &[u8]) -> Result<Self, String> {
        unsafe {
            let data = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if data.is_null() {
                return Err(os_error());
            }
            let memory = Self(data);
            let address = GlobalLock(memory.0);
            if address.is_null() {
                return Err(os_error());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), address.cast::<u8>(), bytes.len());
            GlobalUnlock(memory.0);
            Ok(memory)
        }
    }

    fn publish(mut self, format: u32) -> Result<(), String> {
        if unsafe { SetClipboardData(format, self.0) }.is_null() {
            return Err(os_error());
        }
        self.0 = null_mut(); // Clipboard now owns the allocation.
        Ok(())
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open(hwnd: HWND) -> Result<Self, String> {
        if unsafe { OpenClipboard(hwnd) } == 0 {
            return Err(os_error());
        }
        Ok(Self)
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn prepare(content: &Content) -> (u32, Vec<u8>) {
    match content {
        Content::Text(text) => (
            TEXT,
            wide(text).into_iter().flat_map(u16::to_le_bytes).collect(),
        ),
        Content::Image {
            width,
            height,
            rgba,
        } => {
            const HEADER: usize = 124; // BITMAPV5HEADER
            let mut bytes = vec![0; HEADER];
            let fields = [
                (0, HEADER as u32),
                (4, *width as u32),
                (8, *height as u32),
                (12, (32 << 16) | 1), // 32 bits per pixel, one plane
                (16, 3),              // BI_BITFIELDS
                (20, rgba.len() as u32),
                (40, 0x00ff0000),
                (44, 0x0000ff00),
                (48, 0x000000ff),
                (52, 0xff000000),
                (56, 0x73524742),
                (108, 4), // sRGB, image intent
            ];
            for (offset, value) in fields {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            bytes.reserve(rgba.len());
            // A bottom-up DIB also works with apps that reject top-down DIBs.
            for row in rgba.chunks_exact(width * 4).rev() {
                for &[red, green, blue, alpha] in row.as_chunks::<4>().0 {
                    bytes.extend_from_slice(&[blue, green, red, alpha]);
                }
            }
            (IMAGE, bytes)
        }
        Content::Files(paths) => {
            const HEADER: usize = 20; // DROPFILES
            let mut bytes = vec![0; HEADER];
            bytes[..4].copy_from_slice(&(HEADER as u32).to_le_bytes());
            bytes[16..20].copy_from_slice(&1u32.to_le_bytes()); // fWide
            for path in paths {
                bytes.extend(
                    path.as_os_str()
                        .encode_wide()
                        .chain(std::iter::once(0))
                        .flat_map(u16::to_le_bytes),
                );
            }
            bytes.extend_from_slice(&0u16.to_le_bytes());
            (FILES, bytes)
        }
    }
}

enum Data {
    Full(u32, Vec<u8>),
    Delayed(u32, Deferred),
}

struct Job {
    data: Data,
    expected_revision: u64,
    reply: Sender<Result<Option<u64>, String>>,
}

thread_local! {
    static PROVIDER: RefCell<Option<(u32, Deferred)>> = const { RefCell::new(None) };
}

fn publish(hwnd: HWND, data: Data, expected_revision: u64) -> Result<Option<u64>, String> {
    let marker_format = marker();
    let cloud_format = register("CanUploadToCloudClipboard");
    if marker_format == 0 || cloud_format == 0 {
        return Err(os_error());
    }
    let marker_data = Memory::allocate(&[1])?;
    let cloud_data = Memory::allocate(&0u32.to_le_bytes())?;
    let full = match &data {
        Data::Full(format, bytes) => Some((*format, Memory::allocate(bytes)?)),
        Data::Delayed(_, _) => None,
    };

    let _open = OpenClipboardGuard::open(hwnd)?;
    // Check and replace while holding the native clipboard lock.
    if revision() != expected_revision {
        return Ok(None);
    }
    if unsafe { EmptyClipboard() } == 0 {
        return Err(os_error());
    }
    marker_data.publish(marker_format)?;
    cloud_data.publish(cloud_format)?;
    match data {
        Data::Full(_, _) => {
            let (format, memory) = full.expect("full clipboard data was allocated");
            memory.publish(format)?;
        }
        Data::Delayed(format, deferred) => {
            // A successful registration with no data also returns NULL.
            unsafe {
                SetLastError(0);
                SetClipboardData(format, null_mut());
                if GetLastError() != 0 {
                    return Err(os_error());
                }
            }
            PROVIDER.with_borrow_mut(|entry| *entry = Some((format, deferred)));
        }
    }
    drop(_open);
    let published_revision = revision();
    Ok((unsafe { GetClipboardOwner() } == hwnd).then_some(published_revision))
}

fn render(format: u32, content: &Content) -> Result<(), String> {
    let (native_format, bytes) = prepare(content);
    if native_format != format {
        return Err("unexpected deferred clipboard format".into());
    }
    Memory::allocate(&bytes)?.publish(format)
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        WM_RENDERFORMAT | WM_RENDERALLFORMATS => {
            let provider = PROVIDER.with_borrow(Clone::clone);
            if let Some((format, provider)) = provider {
                let result = if msg == WM_RENDERFORMAT && format == wparam as u32 {
                    // The requesting application already has the clipboard open.
                    provider.read().map_or(Ok(()), |data| render(format, &data))
                } else if msg == WM_RENDERALLFORMATS {
                    // Teardown preserves cached data without starting a request.
                    provider.cached().map_or(Ok(()), |data| {
                        let _open = OpenClipboardGuard::open(hwnd)?;
                        if unsafe { GetClipboardOwner() } == hwnd {
                            render(format, &data)?;
                        }
                        Ok(())
                    })
                } else {
                    Ok(())
                };
                if let Err(error) = result {
                    log::warn!("could not supply Windows clipboard data: {error}");
                }
            }
            0
        }
        WM_DESTROYCLIPBOARD => {
            if let Some((_, provider)) = PROVIDER.with_borrow_mut(Option::take) {
                provider.cancel();
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The hidden window receives format requests independently of the TCP worker.
pub(super) struct Publisher {
    thread_id: u32,
    jobs: Sender<Job>,
    dispatch: Arc<Mutex<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Publisher {
    pub(super) fn new() -> Result<Self, String> {
        let (jobs, receiver) = mpsc::channel::<Job>();
        let (ready, init) = mpsc::sync_channel(1);
        let dispatch = Arc::new(Mutex::new(()));
        let receiving = dispatch.clone();
        let thread = thread::Builder::new()
            .name("rx-switch-clipboard-renderer".into())
            .spawn(move || unsafe {
                let class_name = wide("RxSwitchClipboardRenderer");
                let module = GetModuleHandleW(null());
                let mut class: WNDCLASSW = std::mem::zeroed();
                class.lpfnWndProc = Some(window_proc);
                class.hInstance = module;
                class.lpszClassName = class_name.as_ptr();
                RegisterClassW(&class);
                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    module,
                    null::<c_void>(),
                );
                if hwnd.is_null() {
                    let _ = ready.send(Err(os_error()));
                    return;
                }
                if ready.send(Ok(GetCurrentThreadId())).is_ok() {
                    let mut message: MSG = std::mem::zeroed();
                    while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                        match message.message {
                            PUBLISH if message.hwnd.is_null() => {
                                let job = {
                                    let _dispatch = receiving.lock().unwrap();
                                    receiver.try_recv()
                                };
                                if let Ok(job) = job {
                                    let _ = job.reply.send(publish(
                                        hwnd,
                                        job.data,
                                        job.expected_revision,
                                    ));
                                }
                            }
                            STOP if message.hwnd.is_null() => break,
                            _ => {
                                DispatchMessageW(&message);
                            }
                        }
                    }
                }
                DestroyWindow(hwnd);
            })
            .map_err(|error| error.to_string())?;
        let thread_id = init.recv().map_err(|error| error.to_string())??;
        Ok(Self {
            thread_id,
            jobs,
            dispatch,
            thread: Some(thread),
        })
    }

    fn submit(&self, data: Data, expected_revision: u64) -> Result<Option<u64>, String> {
        let (reply, result) = mpsc::channel();
        {
            // Pair the message with its job. If posting fails, the next message
            // must not pick up this abandoned clipboard write.
            let _dispatch = self.dispatch.lock().unwrap();
            if unsafe { PostThreadMessageW(self.thread_id, PUBLISH, 0, 0) } == 0 {
                return Err(os_error());
            }
            self.jobs
                .send(Job {
                    data,
                    expected_revision,
                    reply,
                })
                .map_err(|error| error.to_string())?;
        }
        result.recv().map_err(|error| error.to_string())?
    }

    pub(super) fn write(
        &self,
        content: &Content,
        expected_revision: u64,
    ) -> Result<Option<u64>, String> {
        let (format, bytes) = prepare(content);
        self.submit(Data::Full(format, bytes), expected_revision)
    }

    pub(super) fn install(
        &self,
        format: Format,
        data: Deferred,
        expected_revision: u64,
    ) -> Result<Option<u64>, String> {
        let format = match format {
            Format::Text => TEXT,
            Format::Image => IMAGE,
        };
        self.submit(Data::Delayed(format, data), expected_revision)
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        if unsafe { PostThreadMessageW(self.thread_id, STOP, 0, 0) } != 0 {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}
