//! Optional exhaustive Vulkan retrieval through the native helper library.
//! GPU top-k stays on the device; a wider shortlist is reranked in FP32.
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::OnceLock;

use anyhow::{Context, bail};
use libloading::Library;
use tracing::{debug, info};

use super::embedding::{Nearest, push_nearest};

type Open = unsafe extern "C" fn(
    *const f32,
    usize,
    usize,
    usize,
    usize,
    c_int,
    *mut c_char,
    usize,
) -> *mut c_void;
type Close = unsafe extern "C" fn(*mut c_void);
type Batch = unsafe extern "C" fn(*mut c_void) -> usize;
type Device = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type Search =
    unsafe extern "C" fn(*mut c_void, *const f32, usize, *mut u32, *mut c_char, usize) -> c_int;

struct Api {
    open: Open,
    close: Close,
    batch: Batch,
    device: Device,
    search: Search,
    _library: Library,
}

impl Api {
    unsafe fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        // SAFETY: the library is user-installed, just like the matcher's FFI
        // library. Version 1 defines the signatures above. Keep it loaded
        // for the entire lifetime of every function pointer and index.
        unsafe {
            let library = Library::new(path)?;
            let version =
                library.get::<unsafe extern "C" fn() -> u32>(b"inference_knn_abi_version\0")?;
            if version() != 1 {
                bail!("unsupported native vector-search ABI");
            }
            Ok(Self {
                open: *library.get(b"inference_knn_open\0")?,
                close: *library.get(b"inference_knn_close\0")?,
                batch: *library.get(b"inference_knn_batch_size\0")?,
                device: *library.get(b"inference_knn_device\0")?,
                search: *library.get(b"inference_knn_search\0")?,
                _library: library,
            })
        }
    }
}

fn native() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let file = format!(
            "{}inference{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        let candidates = match std::env::var_os("MUSICLIB_INFERENCE_LIB").filter(|v| !v.is_empty())
        {
            Some(path) => {
                let path = std::path::PathBuf::from(path);
                // Match ffi::open's config-relative path convention.
                vec![if path.is_relative() && path.components().count() > 1 {
                    crate::app_dirs::config_dir().join(path)
                } else {
                    path
                }]
            }
            None => vec![
                crate::app_dirs::config_dir().join(&file),
                crate::app_dirs::data_dir()
                    .join("inference/lib")
                    .join(&file),
                file.into(),
            ],
        };
        for path in candidates {
            match unsafe { Api::load(&path) } {
                Ok(api) => return Some(api),
                Err(error) => debug!(
                    "GPU vector helper unavailable at {}: {error}",
                    path.display()
                ),
            }
        }
        None
    })
    .as_ref()
}

struct Index<'a> {
    api: &'a Api,
    handle: NonNull<c_void>,
}

impl Drop for Index<'_> {
    fn drop(&mut self) {
        // SAFETY: this index uniquely owns a valid native handle, and its
        // Api keeps the corresponding close function loaded.
        unsafe { (self.api.close)(self.handle.as_ptr()) }
    }
}

fn message(buffer: &[c_char]) -> String {
    // The zero-initialized buffer and snprintf contract ensure termination.
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub(super) fn nearest_rows(
    flat: &[f32],
    dim: usize,
    k: usize,
    queries: &[usize],
) -> Option<anyhow::Result<Vec<Nearest>>> {
    if std::env::var("MUSICLIB_VECTOR_DEVICE").is_ok_and(|v| v.eq_ignore_ascii_case("cpu")) {
        return None;
    }
    let api = native()?;
    Some(search(api, flat, dim, k, queries))
}

fn search(
    api: &Api,
    flat: &[f32],
    dim: usize,
    k: usize,
    queries: &[usize],
) -> anyhow::Result<Vec<Nearest>> {
    let n = flat.len() / dim;
    // Oversampling keeps close candidates available after FP16 rounding;
    // final distances and ordering use the original FP32 vectors.
    let shortlist = k.saturating_mul(2).saturating_add(1).max(64).min(n);
    if shortlist > 256 {
        bail!("GPU vector shortlist exceeds native limit");
    }
    let fp16 = !std::env::var("MUSICLIB_VECTOR_FP16")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "off"));
    let mut error = [0 as c_char; 512];
    // SAFETY: all vectors are contiguous, dimensions are validated by the
    // caller, and the native side copies them before returning. The error
    // buffer is writable for exactly the advertised length.
    let handle = unsafe {
        (api.open)(
            flat.as_ptr(),
            n,
            dim,
            128,
            shortlist,
            i32::from(fp16),
            error.as_mut_ptr(),
            error.len(),
        )
    };
    let index = Index {
        api,
        handle: NonNull::new(handle).with_context(|| message(&error))?,
    };
    let batch = unsafe { (api.batch)(index.handle.as_ptr()) };
    if batch == 0 || batch > 128 {
        bail!("invalid native vector batch size");
    }
    let device = unsafe { (api.device)(index.handle.as_ptr()) };
    if device.is_null() {
        bail!("native vector search returned no device");
    }
    let device = unsafe { CStr::from_ptr(device) }.to_string_lossy();
    info!(
        "Vector search: {device}, {} with FP32 reranking, {} queries against {n} vectors",
        if fp16 { "FP16" } else { "FP32" },
        queries.len()
    );
    let mut packed = Vec::with_capacity(batch * dim);
    let mut candidates = vec![0u32; batch * shortlist];
    let mut result = Vec::with_capacity(queries.len());
    for chunk in queries.chunks(batch) {
        packed.clear();
        for &row in chunk {
            packed.extend_from_slice(&flat[row * dim..(row + 1) * dim]);
        }
        error.fill(0);
        // SAFETY: chunk <= native batch, packed has chunk*dim floats,
        // candidates has capacity for at least chunk*shortlist outputs,
        // and this thread is the sole user of the index.
        let status = unsafe {
            (api.search)(
                index.handle.as_ptr(),
                packed.as_ptr(),
                chunk.len(),
                candidates.as_mut_ptr(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status != 0 {
            bail!("GPU vector search: {}", message(&error));
        }
        for (q, &row) in chunk.iter().enumerate() {
            let a = &flat[row * dim..(row + 1) * dim];
            let mut best = Vec::with_capacity(k + 1);
            for &neighbor in &candidates[q * shortlist..(q + 1) * shortlist] {
                let j = neighbor as usize;
                if j >= n {
                    bail!("GPU returned an invalid vector row");
                }
                if j == row {
                    continue;
                }
                let b = &flat[j * dim..(j + 1) * dim];
                let distance = a.iter().zip(b).map(|(a, b)| (a - b) * (a - b)).sum();
                push_nearest(&mut best, k, distance, neighbor);
            }
            if best.len() != k.min(n.saturating_sub(1)) {
                bail!("incomplete GPU vector shortlist");
            }
            result.push(best);
        }
    }
    Ok(result)
}
