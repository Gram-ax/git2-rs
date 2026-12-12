//! Interfaces for registering custom libgit2 clean/smudge filters.

use std::collections::HashMap;
use std::ffi::{c_void, CStr, CString};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::mem::{self, ManuallyDrop};
use std::ops::Deref;
use std::path::Path;
use std::slice;
use std::sync::{Mutex, OnceLock};

use libc::{c_char, c_int, size_t};

use crate::util::Binding;
use crate::{panic, raw, AttrValue, Error, IntoCString, Oid, Repository};

/// Priority of libgit2's built-in `crlf` filter.
pub const CRLF_PRIORITY: i32 = 0;

/// Priority of libgit2's built-in `ident` filter.
pub const IDENT_PRIORITY: i32 = 100;

/// Standard priority for custom filter drivers (runs after built-in filters on
/// smudge and before them on clean).
pub const DRIVER_PRIORITY: i32 = 200;

/// Direction in which a filter is being applied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum FilterMode {
    /// Exporting from the Git object database to the working directory (smudge).
    Smudge = raw::GIT_FILTER_TO_WORKTREE as u32,
    /// Importing from the working directory to the Git object database (clean).
    Clean = raw::GIT_FILTER_TO_ODB as u32,
}

/// Result of [`CustomFilter::check`] deciding whether to run the filter for a file.
#[derive(Debug, PartialEq, Eq)]
pub enum FilterCheck<P = ()> {
    /// Run the filter on this file with the given per-file payload.
    Apply(P),
    /// Skip this filter and pass the file content through unmodified.
    Passthrough,
}

/// Borrowed handle to the [`Repository`] associated with a [`FilterSource`].
///
/// Only immutable access is provided because filters run while libgit2 holds an
/// active reference to the repository.
pub struct FilterRepository<'a> {
    repo: ManuallyDrop<Repository>,
    _marker: PhantomData<&'a ()>,
}

impl Deref for FilterRepository<'_> {
    type Target = Repository;

    fn deref(&self) -> &Self::Target {
        &self.repo
    }
}

/// Information about the file being filtered.
pub struct FilterSource<'a> {
    raw: *const raw::git_filter_source,
    _marker: PhantomData<&'a ()>,
}

impl<'a> FilterSource<'a> {
    /// Create a `FilterSource` from a raw libgit2 pointer.
    unsafe fn from_raw(raw: *const raw::git_filter_source) -> Self {
        Self {
            raw,
            _marker: PhantomData,
        }
    }

    /// Return the OID of the source blob being filtered, if known.
    ///
    /// During [`FilterMode::Clean`] this is often `None`.
    pub fn id(&self) -> Option<Oid> {
        unsafe {
            let oid_raw = call!(raw::git_filter_source_id(self.raw));
            if oid_raw.is_null() {
                None
            } else {
                Some(Oid::from_raw(oid_raw))
            }
        }
    }

    /// Return the filter direction ([`FilterMode::Smudge`] or [`FilterMode::Clean`]).
    pub fn mode(&self) -> FilterMode {
        unsafe { FilterMode::from_raw(call!(raw::git_filter_source_mode(self.raw))) }
    }

    /// Return the path of the file being filtered as raw bytes, if known.
    pub fn path_bytes(&self) -> Option<&[u8]> {
        unsafe {
            let path = call!(raw::git_filter_source_path(self.raw));
            crate::opt_bytes(self, path)
        }
    }

    /// Return the path of the file being filtered, if known.
    pub fn path(&self) -> Option<&Path> {
        self.path_bytes().map(crate::util::bytes2path)
    }

    /// Return the file mode of the source file, or `None` if unknown (0).
    pub fn filemode(&self) -> Option<u16> {
        unsafe {
            match call!(raw::git_filter_source_filemode(self.raw)) {
                0 => None,
                mode => Some(mode),
            }
        }
    }

    /// Return the raw `git_filter_flag_t` flags active for this filter run.
    pub fn flags(&self) -> u32 {
        unsafe { call!(raw::git_filter_source_flags(self.raw)) }
    }

    /// Return a borrowed view of the repository being filtered.
    pub fn repo(&self) -> FilterRepository<'_> {
        unsafe {
            let repo_ptr = call!(raw::git_filter_source_repo(self.raw));
            FilterRepository {
                repo: ManuallyDrop::new(Repository::from_raw(repo_ptr)),
                _marker: PhantomData,
            }
        }
    }
}

/// Downstream writer passed to [`FilterStream::write`] and [`FilterStream::close`].
///
/// Writes directly into the next `git_writestream` in libgit2's filter pipeline
/// without intermediate whole-file buffering.
pub struct FilterWriter<'a> {
    raw: *mut raw::git_writestream,
    _marker: PhantomData<&'a mut ()>,
}

impl FilterWriter<'_> {
    unsafe fn from_raw(raw: *mut raw::git_writestream) -> Self {
        Self {
            raw,
            _marker: PhantomData,
        }
    }

    /// Write a slice of bytes to the downstream `git_writestream`.
    pub fn write_bytes(&mut self, data: &[u8]) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }
        let write_fn = unsafe { (*self.raw).write }
            .ok_or_else(|| Error::from_str("downstream git_writestream has no write callback"))?;
        let rc = write_fn(self.raw, data.as_ptr().cast::<c_char>(), data.len());
        if rc < 0 {
            Err(Error::last_error(rc))
        } else {
            Ok(())
        }
    }
}

impl Write for FilterWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_bytes(buf).map_err(io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Per-file streaming filter state created by [`CustomFilter::stream`].
///
/// Libgit2 feeds input chunks via [`FilterStream::write`] and signals EOF with
/// [`FilterStream::close`]. Implementations write transformed bytes into `next`.
/// If [`FilterStream::write`] returns an error, [`FilterStream::close`] is NOT
/// called and the stream is simply dropped.
pub trait FilterStream {
    /// Process the next chunk of input bytes, optionally writing output to `next`.
    fn write(&mut self, data: &[u8], next: &mut FilterWriter<'_>) -> Result<(), Error>;

    /// Finish filtering at EOF, flushing any remaining output to `next`.
    fn close(self, next: &mut FilterWriter<'_>) -> Result<(), Error>;
}

/// Trait implemented by custom libgit2 clean/smudge filters.
///
/// Registered filters live in libgit2's global filter registry and may be
/// invoked concurrently from multiple threads, so implementations must be
/// `Send + Sync + 'static`.
pub trait CustomFilter: Send + Sync + 'static {
    /// Per-file state created in [`CustomFilter::check`] and passed to
    /// [`CustomFilter::stream`].
    type Payload: Send + 'static;

    /// Streaming state created per file by [`CustomFilter::stream`].
    type Stream: FilterStream;

    /// Whitespace-separated list of gitattributes to match (for example
    /// `"filter=lfs"` or `"eol crlf text"`).
    ///
    /// See libgit2's `git_filter.attributes` documentation for matching rules.
    fn attributes(&self) -> &str;

    /// Called lazily by libgit2 when the filter is first used.
    fn init(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Called for each matching file to decide whether to apply the filter and
    /// optionally produce per-file payload state.
    ///
    /// `attrs` contains the resolved [`AttrValue`] for each attribute token in
    /// [`CustomFilter::attributes`], or an empty slice if no attributes were
    /// requested or none were set on the file.
    fn check(
        &self,
        src: &FilterSource<'_>,
        attrs: &[AttrValue<'_>],
    ) -> Result<FilterCheck<Self::Payload>, Error>;

    /// Create a [`FilterStream`] to transform the contents of a single file.
    fn stream(
        &self,
        payload: &mut Self::Payload,
        src: &FilterSource<'_>,
    ) -> Result<Self::Stream, Error>;

    /// Called by libgit2 when an initialized filter is unregistered or shut down.
    fn shutdown(&self) {}
}

struct RegisteredFilter {
    ptr: *mut c_void,
    drop_fn: unsafe fn(*mut c_void),
}

// SAFETY: `ptr` points to a heap-allocated `FilterBox<F>` where `F: Send + Sync + 'static`.
// It is only dropped after `git_filter_unregister` has removed it from libgit2's registry.
unsafe impl Send for RegisteredFilter {}

fn registry() -> &'static Mutex<HashMap<String, RegisteredFilter>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, RegisteredFilter>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe fn drop_filter_box<F: CustomFilter>(ptr: *mut c_void) {
    drop(Box::from_raw(ptr as *mut FilterBox<F>));
}

/// Register a custom filter in libgit2's global filter registry.
///
/// The filter will be invoked in ascending `priority` order during smudge
/// (to worktree) and descending `priority` order during clean (to ODB).
///
/// # Safety
///
/// Libgit2's filter registry is global and not thread-safe with respect to
/// concurrent filter usage. Callers must ensure no other thread is currently
/// using git filters (e.g. performing checkouts, staging, or diffs) while
/// registering a filter.
pub unsafe fn register<F: CustomFilter>(
    name: &str,
    filter: F,
    priority: i32,
) -> Result<(), Error> {
    crate::init();

    let name_cstr = name.into_c_string()?;
    let attrs_str = filter.attributes();
    let attr_count = count_attrs(attrs_str);
    let attrs_cstr = attrs_str.into_c_string()?;

    let mut boxed = Box::new(FilterBox {
        raw: mem::zeroed(),
        filter,
        _attributes: attrs_cstr,
        attr_count,
    });

    if let Err(err) = init_filter_box(&mut boxed) {
        return Err(err);
    }

    let ptr = Box::into_raw(boxed);

    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let rc = raw::git_filter_register(name_cstr.as_ptr(), ptr as *mut raw::git_filter, priority);
    if rc < 0 {
        let err = Error::last_error(rc);
        drop(Box::from_raw(ptr));
        return Err(err);
    }

    guard.insert(
        name.to_owned(),
        RegisteredFilter {
            ptr: ptr as *mut c_void,
            drop_fn: drop_filter_box::<F>,
        },
    );

    Ok(())
}

/// Unregister a previously registered custom filter by name and free its
/// Rust state.
///
/// Built-in filters (`"crlf"`, `"ident"`) cannot be unregistered and will
/// return an error.
///
/// # Safety
///
/// Libgit2's filter registry is global and not thread-safe with respect to
/// concurrent filter usage. Callers must ensure no other thread is currently
/// using this filter or any active `git_filter_list` referencing it.
pub unsafe fn unregister(name: &str) -> Result<(), Error> {
    crate::init();

    let name_cstr = name.into_c_string()?;
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let rc = raw::git_filter_unregister(name_cstr.as_ptr());
    if rc < 0 {
        return Err(Error::last_error(rc));
    }

    if let Some(reg) = guard.remove(name) {
        (reg.drop_fn)(reg.ptr);
    }

    Ok(())
}

#[repr(C)]
struct FilterBox<F: CustomFilter> {
    raw: raw::git_filter,
    filter: F,
    // Keeps `raw.attributes` valid for the lifetime of `FilterBox`.
    _attributes: CString,
    attr_count: usize,
}

unsafe fn init_filter_box<F: CustomFilter>(boxed: &mut FilterBox<F>) -> Result<(), Error> {
    try_call!(raw::git_filter_init(
        &mut boxed.raw as *mut raw::git_filter,
        raw::GIT_FILTER_VERSION
    ));
    boxed.raw.attributes = boxed._attributes.as_ptr();
    boxed.raw.initialize = Some(on_init::<F>);
    boxed.raw.shutdown = Some(on_shutdown::<F>);
    boxed.raw.check = Some(on_check::<F>);
    boxed.raw.apply = None;
    boxed.raw.stream = Some(on_stream::<F>);
    boxed.raw.cleanup = Some(on_cleanup::<F>);
    Ok(())
}

/// Matches libgit2's `filter_def_scan_attrs` ASCII whitespace tokenization.
fn count_attrs(attrs: &str) -> usize {
    let mut count = 0;
    let mut in_token = false;
    for b in attrs.as_bytes() {
        let is_space = matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
        if is_space {
            in_token = false;
        } else if !in_token {
            in_token = true;
            count += 1;
        }
    }
    count
}

unsafe fn set_git_error(err: &Error) -> c_int {
    if let Ok(s) = CString::new(err.message()) {
        raw::git_error_set_str(err.class() as c_int, s.as_ptr());
    } else if let Ok(s) = CString::new(err.message().replace('\0', " ")) {
        raw::git_error_set_str(err.class() as c_int, s.as_ptr());
    }
    let code = err.raw_code();
    if code < 0 && code != raw::GIT_PASSTHROUGH {
        code
    } else {
        raw::GIT_ERROR
    }
}

unsafe fn call_next_close(next: *mut raw::git_writestream) -> c_int {
    if let Some(close_fn) = (*next).close {
        close_fn(next)
    } else {
        0
    }
}

extern "C" fn on_init<F: CustomFilter>(filter: *mut raw::git_filter) -> c_int {
    let ok = panic::wrap(|| unsafe {
        let filter_box = &*(filter as *const FilterBox<F>);
        filter_box.filter.init()
    });

    match ok {
        Some(Ok(())) => 0,
        Some(Err(e)) => unsafe { set_git_error(&e) },
        None => raw::GIT_ERROR,
    }
}

extern "C" fn on_shutdown<F: CustomFilter>(filter: *mut raw::git_filter) {
    panic::wrap(|| unsafe {
        let filter_box = &*(filter as *const FilterBox<F>);
        filter_box.filter.shutdown();
    });
}

extern "C" fn on_check<F: CustomFilter>(
    filter: *mut raw::git_filter,
    payload: *mut *mut c_void,
    src: *const raw::git_filter_source,
    attr_values: *const *const c_char,
) -> c_int {
    let ok = panic::wrap(|| unsafe {
        let filter_box = &*(filter as *const FilterBox<F>);
        let src = FilterSource::from_raw(src);

        let mut attrs = Vec::new();
        if !attr_values.is_null() && filter_box.attr_count > 0 {
            attrs.reserve(filter_box.attr_count);
            for i in 0..filter_box.attr_count {
                let ptr = *attr_values.add(i);
                let bytes = if ptr.is_null() {
                    None
                } else {
                    Some(CStr::from_ptr(ptr).to_bytes())
                };
                attrs.push(AttrValue::from_bytes(bytes));
            }
        }

        filter_box.filter.check(&src, &attrs)
    });

    match ok {
        Some(Ok(FilterCheck::Apply(p))) => {
            unsafe {
                *payload = Box::into_raw(Box::new(p)) as *mut c_void;
            }
            0
        }
        Some(Ok(FilterCheck::Passthrough)) => raw::GIT_PASSTHROUGH,
        Some(Err(e)) => unsafe { set_git_error(&e) },
        None => raw::GIT_ERROR,
    }
}

#[repr(C)]
struct StreamWrapper<S: FilterStream> {
    raw: raw::git_writestream,
    next: *mut raw::git_writestream,
    state: Option<S>,
    failed: bool,
}

extern "C" fn on_stream<F: CustomFilter>(
    out: *mut *mut raw::git_writestream,
    filter: *mut raw::git_filter,
    payload: *mut *mut c_void,
    src: *const raw::git_filter_source,
    next: *mut raw::git_writestream,
) -> c_int {
    let ok = panic::wrap(|| unsafe {
        let filter_box = &*(filter as *const FilterBox<F>);
        if payload.is_null() || (*payload).is_null() {
            return Err(Error::from_str("filter stream called without payload"));
        }
        let payload_ref = &mut *((*payload) as *mut F::Payload);
        let src = FilterSource::from_raw(src);
        filter_box.filter.stream(payload_ref, &src)
    });

    match ok {
        Some(Ok(state)) => {
            let wrapper = Box::new(StreamWrapper {
                raw: raw::git_writestream {
                    write: Some(stream_write::<F::Stream>),
                    close: Some(stream_close::<F::Stream>),
                    free: Some(stream_free::<F::Stream>),
                },
                next,
                state: Some(state),
                failed: false,
            });
            unsafe {
                *out = Box::into_raw(wrapper) as *mut raw::git_writestream;
            }
            0
        }
        Some(Err(e)) => unsafe { set_git_error(&e) },
        None => raw::GIT_ERROR,
    }
}

extern "C" fn stream_write<S: FilterStream>(
    stream: *mut raw::git_writestream,
    buffer: *const c_char,
    len: size_t,
) -> c_int {
    let wrapper = unsafe { &mut *(stream as *mut StreamWrapper<S>) };
    if wrapper.failed {
        return raw::GIT_ERROR;
    }

    let ok = panic::wrap(std::panic::AssertUnwindSafe(|| unsafe {
        let data = if len == 0 {
            &[]
        } else {
            slice::from_raw_parts(buffer.cast::<u8>(), len)
        };
        let state = wrapper
            .state
            .as_mut()
            .ok_or_else(|| Error::from_str("write called on closed filter stream"))?;
        let mut writer = FilterWriter::from_raw(wrapper.next);
        state.write(data, &mut writer)
    }));

    match ok {
        Some(Ok(())) => 0,
        Some(Err(e)) => {
            wrapper.failed = true;
            unsafe { set_git_error(&e) }
        }
        None => {
            wrapper.failed = true;
            raw::GIT_ERROR
        }
    }
}

extern "C" fn stream_close<S: FilterStream>(stream: *mut raw::git_writestream) -> c_int {
    let wrapper = unsafe { &mut *(stream as *mut StreamWrapper<S>) };
    let state = wrapper.state.take();

    if wrapper.failed {
        // Drop stream state without finalizing so partial writes are aborted.
        drop(state);
        unsafe {
            let saved = Error::last_error(raw::GIT_ERROR);
            call_next_close(wrapper.next);
            return set_git_error(&saved);
        }
    }

    let Some(state) = state else {
        return 0;
    };

    let ok = panic::wrap(std::panic::AssertUnwindSafe(|| unsafe {
        let mut writer = FilterWriter::from_raw(wrapper.next);
        state.close(&mut writer)
    }));

    match ok {
        Some(Ok(())) => unsafe { call_next_close(wrapper.next) },
        Some(Err(e)) => unsafe {
            // Libgit2 requires downstream streams to be closed even on error.
            call_next_close(wrapper.next);
            set_git_error(&e)
        },
        None => unsafe {
            call_next_close(wrapper.next);
            raw::GIT_ERROR
        },
    }
}

extern "C" fn stream_free<S: FilterStream>(stream: *mut raw::git_writestream) {
    if !stream.is_null() {
        unsafe {
            drop(Box::from_raw(stream as *mut StreamWrapper<S>));
        }
    }
}

extern "C" fn on_cleanup<F: CustomFilter>(
    _filter: *mut raw::git_filter,
    payload: *mut c_void,
) {
    if !payload.is_null() {
        panic::wrap(|| unsafe {
            drop(Box::from_raw(payload as *mut F::Payload));
        });
    }
}

impl Binding for FilterMode {
    type Raw = raw::git_filter_mode_t;

    unsafe fn from_raw(raw: raw::git_filter_mode_t) -> FilterMode {
        match raw {
            raw::GIT_FILTER_TO_WORKTREE => FilterMode::Smudge,
            raw::GIT_FILTER_TO_ODB => FilterMode::Clean,
            _ => unreachable!(),
        }
    }

    fn raw(&self) -> raw::git_filter_mode_t {
        match self {
            FilterMode::Smudge => raw::GIT_FILTER_TO_WORKTREE,
            FilterMode::Clean => raw::GIT_FILTER_TO_ODB,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::build::CheckoutBuilder;

    // Serialize tests that mutate libgit2's global filter registry.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct CountingPayload {
        drops: Arc<AtomicUsize>,
        mode: FilterMode,
    }

    impl Drop for CountingPayload {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct UpperLowerFilter {
        attrs: String,
        init_called: Arc<AtomicBool>,
        shutdown_called: Arc<AtomicBool>,
        payload_drops: Arc<AtomicUsize>,
        seen_attrs: Arc<Mutex<Vec<String>>>,
        fail_on_write: Arc<AtomicBool>,
        fail_on_close: Arc<AtomicBool>,
    }

    struct UpperLowerStream {
        mode: FilterMode,
        fail_on_write: Arc<AtomicBool>,
        fail_on_close: Arc<AtomicBool>,
        bytes_seen: usize,
    }

    impl FilterStream for UpperLowerStream {
        fn write(&mut self, data: &[u8], next: &mut FilterWriter<'_>) -> Result<(), Error> {
            if self.fail_on_write.load(Ordering::SeqCst) {
                return Err(Error::from_str("simulated write failure"));
            }
            self.bytes_seen += data.len();
            let transformed: Vec<u8> = match self.mode {
                FilterMode::Clean => data.iter().map(|b| b.to_ascii_uppercase()).collect(),
                FilterMode::Smudge => data.iter().map(|b| b.to_ascii_lowercase()).collect(),
            };
            next.write_all(&transformed)
                .map_err(|e| Error::from_str(&e.to_string()))
        }

        fn close(self, next: &mut FilterWriter<'_>) -> Result<(), Error> {
            if self.fail_on_close.load(Ordering::SeqCst) {
                return Err(Error::from_str("simulated close failure"));
            }
            let _ = next;
            Ok(())
        }
    }

    impl CustomFilter for UpperLowerFilter {
        type Payload = CountingPayload;
        type Stream = UpperLowerStream;

        fn attributes(&self) -> &str {
            &self.attrs
        }

        fn init(&self) -> Result<(), Error> {
            self.init_called.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn check(
            &self,
            src: &FilterSource<'_>,
            attrs: &[AttrValue<'_>],
        ) -> Result<FilterCheck<Self::Payload>, Error> {
            if let Some(path) = src.path() {
                if path.extension().and_then(|e| e.to_str()) == Some("skip") {
                    return Ok(FilterCheck::Passthrough);
                }
            }

            let mut guard = self.seen_attrs.lock().unwrap();
            for attr in attrs {
                if let AttrValue::String(s) = attr {
                    guard.push((*s).to_owned());
                }
            }

            // Verify repository access works without mutating.
            assert!(!src.repo().path().as_os_str().is_empty());

            Ok(FilterCheck::Apply(CountingPayload {
                drops: Arc::clone(&self.payload_drops),
                mode: src.mode(),
            }))
        }

        fn stream(
            &self,
            payload: &mut Self::Payload,
            src: &FilterSource<'_>,
        ) -> Result<Self::Stream, Error> {
            assert_eq!(payload.mode, src.mode());
            Ok(UpperLowerStream {
                mode: src.mode(),
                fail_on_write: Arc::clone(&self.fail_on_write),
                fail_on_close: Arc::clone(&self.fail_on_close),
                bytes_seen: 0,
            })
        }

        fn shutdown(&self) {
            self.shutdown_called.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn clean_smudge_passthrough_and_unregister() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_td, repo) = crate::test::repo_init();

        let init_called = Arc::new(AtomicBool::new(false));
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let payload_drops = Arc::new(AtomicUsize::new(0));
        let seen_attrs = Arc::new(Mutex::new(Vec::new()));
        let fail_on_write = Arc::new(AtomicBool::new(false));
        let fail_on_close = Arc::new(AtomicBool::new(false));

        let filter = UpperLowerFilter {
            attrs: "filter=case-test".to_owned(),
            init_called: Arc::clone(&init_called),
            shutdown_called: Arc::clone(&shutdown_called),
            payload_drops: Arc::clone(&payload_drops),
            seen_attrs: Arc::clone(&seen_attrs),
            fail_on_write: Arc::clone(&fail_on_write),
            fail_on_close: Arc::clone(&fail_on_close),
        };

        unsafe { register("case-test", filter, DRIVER_PRIORITY) }.unwrap();

        let workdir = repo.workdir().unwrap();
        fs::write(
            workdir.join(".gitattributes"),
            "*.txt filter=case-test\n*.skip filter=case-test\n",
        )
        .unwrap();
        // Large enough to span multiple libgit2 filter I/O chunks.
        let large_input = "Hello World!\n".repeat(4096);
        fs::write(workdir.join("hello.txt"), &large_input).unwrap();
        fs::write(workdir.join("keep.skip"), "Keep Mixed Case").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new(".gitattributes")).unwrap();
        index.add_path(Path::new("hello.txt")).unwrap();
        index.add_path(Path::new("keep.skip")).unwrap();
        index.write().unwrap();

        assert!(init_called.load(Ordering::SeqCst));
        assert!(seen_attrs.lock().unwrap().iter().any(|a| a == "case-test"));

        // Clean turned `hello.txt` uppercase in the ODB, while `keep.skip` passed through.
        let entry = index.get_path(Path::new("hello.txt"), 0).unwrap();
        let blob = repo.find_blob(entry.id).unwrap();
        assert_eq!(blob.content(), large_input.to_ascii_uppercase().as_bytes());

        let skip_entry = index.get_path(Path::new("keep.skip"), 0).unwrap();
        let skip_blob = repo.find_blob(skip_entry.id).unwrap();
        assert_eq!(skip_blob.content(), b"Keep Mixed Case");

        // Commit and re-checkout to exercise smudge.
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = repo.signature().unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let commit_id = repo
            .commit(Some("HEAD"), &sig, &sig, "test filter", &tree, &[&head])
            .unwrap();
        let commit = repo.find_commit(commit_id).unwrap();

        fs::remove_file(workdir.join("hello.txt")).unwrap();
        let mut opts = CheckoutBuilder::new();
        opts.force().path("hello.txt");
        repo.checkout_tree(commit.as_object(), Some(&mut opts))
            .unwrap();

        let smudged = fs::read_to_string(workdir.join("hello.txt")).unwrap();
        assert_eq!(smudged, large_input.to_ascii_lowercase());
        assert!(payload_drops.load(Ordering::SeqCst) >= 2);

        // Verify error propagation from write and close.
        fail_on_write.store(true, Ordering::SeqCst);
        fs::write(workdir.join("hello.txt"), "trigger write error").unwrap();
        let err = index.add_path(Path::new("hello.txt")).unwrap_err();
        assert!(
            err.message().contains("simulated write failure"),
            "unexpected error message: {}",
            err.message()
        );
        fail_on_write.store(false, Ordering::SeqCst);

        fail_on_close.store(true, Ordering::SeqCst);
        let err = index.add_path(Path::new("hello.txt")).unwrap_err();
        assert!(
            err.message().contains("simulated close failure"),
            "unexpected error message: {}",
            err.message()
        );
        fail_on_close.store(false, Ordering::SeqCst);

        unsafe { unregister("case-test") }.unwrap();
        assert!(shutdown_called.load(Ordering::SeqCst));
    }

    #[test]
    fn unregister_unused_filter_drops_box() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        struct DropFilter(Arc<AtomicBool>);
        impl Drop for DropFilter {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        struct NoopStream;
        impl FilterStream for NoopStream {
            fn write(&mut self, data: &[u8], next: &mut FilterWriter<'_>) -> Result<(), Error> {
                next.write_bytes(data)
            }
            fn close(self, _next: &mut FilterWriter<'_>) -> Result<(), Error> {
                Ok(())
            }
        }
        impl CustomFilter for DropFilter {
            type Payload = ();
            type Stream = NoopStream;
            fn attributes(&self) -> &str {
                "filter=unused-drop-test"
            }
            fn check(
                &self,
                _src: &FilterSource<'_>,
                _attrs: &[AttrValue<'_>],
            ) -> Result<FilterCheck<()>, Error> {
                Ok(FilterCheck::Passthrough)
            }
            fn stream(&self, _payload: &mut (), _src: &FilterSource<'_>) -> Result<NoopStream, Error> {
                Ok(NoopStream)
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        unsafe { register("unused-drop-test", DropFilter(Arc::clone(&dropped)), 200) }.unwrap();
        assert!(!dropped.load(Ordering::SeqCst));

        // Duplicate registration must fail and drop the second instance immediately.
        let dup_dropped = Arc::new(AtomicBool::new(false));
        let err = unsafe {
            register(
                "unused-drop-test",
                DropFilter(Arc::clone(&dup_dropped)),
                200,
            )
        }
        .unwrap_err();
        assert_eq!(err.code(), crate::ErrorCode::Exists);
        assert!(dup_dropped.load(Ordering::SeqCst));

        unsafe { unregister("unused-drop-test") }.unwrap();
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn count_attrs_matches_whitespace_rules() {
        assert_eq!(count_attrs(""), 0);
        assert_eq!(count_attrs("   \t\n "), 0);
        assert_eq!(count_attrs("filter=lfs"), 1);
        assert_eq!(count_attrs("eol crlf text"), 3);
        assert_eq!(count_attrs("  +text   -binary\tfilter=*  "), 3);
    }
}
