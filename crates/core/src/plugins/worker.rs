//! CPA ABI 1, JSON schemas through 10. This boundary is for explicitly trusted
//! libraries only. A native module has the privileges of the server process.
use super::{MAX_RPC, pipe};
use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::{sync::Arc, time::Duration};

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    mem::ManuallyDrop,
    path::Path,
    ptr, slice,
};

#[repr(C)]
struct Buffer {
    ptr: *mut c_void,
    len: usize,
}
type Free = unsafe extern "C" fn(*mut c_void, usize);
type HostCall =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const u8, usize, *mut Buffer) -> c_int;
type Call = unsafe extern "C" fn(*mut c_char, *mut u8, usize, *mut Buffer) -> c_int;
#[repr(C)]
struct Host {
    version: u32,
    context: *mut c_void,
    call: HostCall,
    free: Free,
}
// SAFETY: the host table is immutable after initialization. Its only raw
// pointer targets a thread-safe RPC peer owned by the native worker;
// shutdown joins the plugin before either allocation can be released.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}
#[repr(C)]
#[derive(Default)]
struct Exports {
    version: u32,
    call: Option<Call>,
    free: Option<Free>,
    shutdown: Option<unsafe extern "C" fn()>,
}
type Initialize = unsafe extern "C" fn(*const Host, *mut Exports) -> c_int;

unsafe extern "C" fn free(data: *mut c_void, len: usize) {
    if !data.is_null() {
        // Allocated by callback below as a boxed byte slice.
        unsafe {
            drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                data.cast::<u8>(),
                len,
            )))
        }
    }
}
unsafe extern "C" fn callback(
    ctx: *mut c_void,
    method: *const c_char,
    data: *const u8,
    len: usize,
    out: *mut Buffer,
) -> c_int {
    if ctx.is_null() || method.is_null() || out.is_null() || data.is_null() || len > MAX_RPC {
        return 1;
    }
    // The ABI guarantees validity for the duration of this call. No memory
    // supplied by the plugin is retained after returning.
    let peer = unsafe { &*ctx.cast::<pipe::Peer>() };
    let method = unsafe { CStr::from_ptr(method) }.to_bytes();
    let bytes = unsafe { slice::from_raw_parts(data, len) };
    let result = peer
        .request(method, bytes, Duration::from_secs(3610), &|| true)
        .unwrap_or_else(|_| {
            br#"{"ok":false,"error":{"code":"unavailable","message":"Host unavailable"}}"#.to_vec()
        })
        .into_boxed_slice();
    unsafe {
        *out = Buffer {
            len: result.len(),
            ptr: Box::into_raw(result).cast(),
        }
    };
    0
}

struct Native {
    api: Exports,
    _host: Box<Host>,
    _peer: Arc<pipe::Peer>,
    // Go c-shared runtimes may keep native threads after plugin.shutdown.
    // Never unload them or replace their code while this process lives.
    _library: ManuallyDrop<Library>,
}
impl Native {
    pub fn load(path: &Path, peer: Arc<pipe::Peer>) -> Result<Self> {
        let host = Box::new(Host {
            version: 1,
            context: Arc::as_ptr(&peer).cast_mut().cast(),
            call: callback,
            free,
        });
        let mut api = Exports::default();
        // Some c-shared plugins keep the pointer to the table itself.
        let library =
            ManuallyDrop::new(unsafe { Library::new(path) }.context("无法打开指定的原生插件")?);
        let init = unsafe { library.get::<Initialize>(b"cliproxy_plugin_init\0") }
            .context("缺少 CPA 插件入口")?;
        let status = unsafe { init(&*host, &mut api) };
        ensure!(
            status == 0
                && api.version == 1
                && api.call.is_some()
                && api.free.is_some()
                && api.shutdown.is_some(),
            "CPA 插件 ABI 不兼容"
        );
        Ok(Self {
            _peer: peer,
            api,
            _host: host,
            _library: library,
        })
    }
    fn invoke(&self, method: &[u8], data: &mut [u8]) -> Vec<u8> {
        if method == b"__close" {
            self.invoke(b"plugin.quiesce", &mut [b'{', b'}']);
            self.invoke(b"plugin.shutdown", &mut [b'{', b'}']);
            unsafe { (self.api.shutdown.unwrap())() }
            std::process::exit(0)
        }
        let mut out = Buffer {
            ptr: ptr::null_mut(),
            len: 0,
        };
        let Ok(method) = std::ffi::CString::new(method) else {
            return vec![];
        };
        let mut name = method.into_bytes_with_nul();
        // The pipe owns this frame exclusively for the synchronous ABI call.
        // The reply still belongs to the plugin until its free function runs.
        let status = unsafe {
            (self.api.call.unwrap())(
                name.as_mut_ptr().cast(),
                data.as_mut_ptr(),
                data.len(),
                &mut out,
            )
        };
        if out.ptr.is_null() {
            return vec![];
        }
        let mut reply = Vec::new();
        if out.len < MAX_RPC {
            reply.reserve(out.len + 1);
            reply.push(u8::from(status != 0));
            reply
                .extend_from_slice(unsafe { slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) });
        }
        unsafe { (self.api.free.unwrap())(out.ptr, out.len) };
        reply
    }
}

pub fn worker(path: &Path) -> Result<()> {
    let (reader, peer) = pipe::child_pipes()?;
    // Start the read loop before dlopen. Initialization itself may
    // synchronously call back into the host.
    let path = path.to_owned();
    let rpc = peer.clone();
    let library = std::sync::OnceLock::new();
    pipe::serve(
        reader,
        peer,
        Arc::new(move |method, data| {
            let native = library.get_or_init(|| match Native::load(&path, rpc.clone()) {
                Ok(native) => Box::leak(Box::new(native)) as &'static Native,
                Err(_) => std::process::exit(1),
            });
            native.invoke(method, data)
        }),
        pipe::OVERLOAD_WORKER,
    );
    std::process::exit(0)
}
