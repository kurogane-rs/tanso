//! Loads libcef when the application starts.
//!
//! The bindings link nothing at build time. Each function libcef exports
//! resolves by name when [`load_libcef`] opens the library. Building needs no
//! CEF distribution and the application decides which CEF it runs. Loading
//! checks that the library is the CEF build the bindings were generated from.

use std::{
    ffi::CStr,
    fmt,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, PoisonError},
};

use crate::LibcefFunctions;

/// Windows file name of libcef in a CEF distribution's root.
#[cfg(target_os = "windows")]
pub const LIBCEF_FILE: &str = "libcef.dll";
/// Linux file name of libcef in a CEF distribution's root.
#[cfg(target_os = "linux")]
pub const LIBCEF_FILE: &str = "libcef.so";
/// macOS path of libcef in a CEF distribution's root or in an application
/// bundle's `Contents/Frameworks`.
#[cfg(target_os = "macos")]
pub const LIBCEF_FILE: &str = "Chromium Embedded Framework.framework/Chromium Embedded Framework";

/// libcef opened once and never closed (CEF cannot be unloaded).
pub struct Library(libloading::Library);

impl Library {
    /// Resolves an exported symbol as a value of `T`.
    ///
    /// # Safety
    ///
    /// `T` must be the symbol's type.
    pub(crate) unsafe fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, LoadError> {
        unsafe { self.0.get::<T>(name) }
            .map(|symbol| *symbol)
            .map_err(|source| LoadError::Symbol {
                name: name.to_string_lossy().into_owned(),
                source,
            })
    }
}

/// Why libcef could not be loaded.
#[derive(Debug)]
pub enum LoadError {
    /// The library at `path` could not be opened.
    Open {
        path: PathBuf,
        source: libloading::Error,
    },
    /// The library lacks a function the bindings call; it is not the CEF
    /// they were generated for.
    Symbol {
        name: String,
        source: libloading::Error,
    },
    /// The library at `path` is CEF commit `found` rather than `expected`
    /// (the `CEF_VERSION` the bindings were generated from).
    VersionMismatch {
        path: PathBuf,
        found: String,
        expected: String,
    },
    /// The process already runs another libcef.
    AlreadyLoaded { loaded: PathBuf, requested: PathBuf },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { path, .. } => write!(f, "cannot load {}", path.display()),
            Self::Symbol { name, .. } => write!(
                f,
                "libcef has no {name}; it is not CEF {}.{}.{}",
                crate::CEF_VERSION_MAJOR,
                crate::CEF_VERSION_MINOR,
                crate::CEF_VERSION_PATCH
            ),
            Self::VersionMismatch {
                path,
                found,
                expected,
            } => write!(
                f,
                "{} is CEF commit {found}, not CEF {expected} which these bindings were generated for",
                path.display()
            ),
            Self::AlreadyLoaded { loaded, requested } => write!(
                f,
                "cannot load {}: this process already runs {}",
                requested.display(),
                loaded.display()
            ),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open { source, .. } | Self::Symbol { source, .. } => Some(source),
            Self::VersionMismatch { .. } | Self::AlreadyLoaded { .. } => None,
        }
    }
}

struct Loaded {
    path: PathBuf,
    functions: LibcefFunctions,
    // Keeps the functions' code mapped; the static holds it and never drops it
    _library: Library,
}

static LOADED: OnceLock<Loaded> = OnceLock::new();
static LOADING: Mutex<()> = Mutex::new(());

/// Loads libcef from `path` and resolves the functions it exports.
///
/// `path` names `libcef.dll`, `libcef.so` or the macOS framework's binary
/// (see [`crate::find_cef_dir`]). Loading comes before any other call into
/// CEF. It fixes the process's CEF API version to the bindings'
/// (`CEF_API_VERSION_LAST`) as the first `cef_api_hash` call does. It refuses
/// a library that is not the CEF build the bindings were generated from.
/// Loading the same path again does nothing. Another path once one is loaded
/// is an error; a process runs one CEF.
///
/// On macOS a framework dyld mapped at launch counts as loaded (an
/// application that links it at launch has one). Loading takes that image
/// when it is the file `path` names and refuses any other.
///
/// # Safety
///
/// `path` must name a library whose initializers are safe to run; opening it
/// runs them.
pub unsafe fn load_libcef(path: &Path) -> Result<(), LoadError> {
    let _loading = LOADING.lock().unwrap_or_else(PoisonError::into_inner);

    if let Some(loaded) = LOADED.get() {
        if loaded.path == path {
            return Ok(());
        }
        return Err(LoadError::AlreadyLoaded {
            loaded: loaded.path.clone(),
            requested: path.to_owned(),
        });
    }

    let library = unsafe { open(path) }?;
    let functions = LibcefFunctions::resolve(&library)?;
    if let Err(found) = unsafe { check_build(&functions) } {
        // Its initializers ran; it stays mapped rather than being unloaded
        std::mem::forget(library);
        return Err(LoadError::VersionMismatch {
            path: path.to_owned(),
            found,
            expected: bindings_version().to_owned(),
        });
    }
    let _ = LOADED.set(Loaded {
        path: path.to_owned(),
        functions,
        _library: library,
    });

    Ok(())
}

/// Fixes the API version and compares the library's commit with the one in
/// `CEF_VERSION`. Returns the library's commit as the error when they differ.
///
/// # Safety
///
/// `functions` must be a loaded libcef's.
unsafe fn check_build(functions: &LibcefFunctions) -> Result<(), String> {
    // Only the first call's version counts for the whole process
    unsafe { (functions.cef_api_hash)(crate::CEF_API_VERSION_LAST, 0) };

    // Entry 2 is the library's CEF_COMMIT_HASH
    let found = unsafe { (functions.cef_api_hash)(crate::CEF_API_VERSION_LAST, 2) };
    let found = if found.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(found) }
            .to_string_lossy()
            .into_owned()
    };

    let expected = bindings_commit();
    if !expected.is_empty() && found.starts_with(expected) {
        Ok(())
    } else {
        Err(found)
    }
}

/// Returns the `CEF_VERSION` of the bindings
/// (`154.0.33+ga03e714+chromium-154.0.8037.94` for example).
fn bindings_version() -> &'static str {
    CStr::from_bytes_with_nul(crate::CEF_VERSION)
        .ok()
        .and_then(|version| version.to_str().ok())
        .unwrap_or_default()
}

/// Returns the abbreviated commit in `CEF_VERSION` (`a03e714` in
/// `154.0.33+ga03e714+chromium-154.0.8037.94`).
fn bindings_commit() -> &'static str {
    bindings_version()
        .split('+')
        .nth(1)
        .and_then(|commit| commit.strip_prefix('g'))
        .unwrap_or_default()
}

/// Returns the path of the libcef this process loaded once [`load_libcef`]
/// has.
pub fn libcef_path() -> Option<&'static Path> {
    LOADED.get().map(|loaded| loaded.path.as_path())
}

#[inline]
pub(crate) fn functions() -> &'static LibcefFunctions {
    match LOADED.get() {
        Some(loaded) => &loaded.functions,
        None => not_loaded(),
    }
}

#[cold]
fn not_loaded() -> ! {
    panic!("libcef is not loaded; call tanso_sys::load_libcef before any other CEF function")
}

/// Returns the error for a library at `path` that would not open.
fn open_failed(path: &Path) -> impl FnOnce(libloading::Error) -> LoadError + '_ {
    move |source| LoadError::Open {
        path: path.to_owned(),
        source,
    }
}

#[cfg(target_os = "windows")]
unsafe fn open(path: &Path) -> Result<Library, LoadError> {
    use libloading::os::windows;

    // Load libcef's own DLLs (chrome_elf.dll and the rest) from its directory
    unsafe { windows::Library::load_with_flags(path, windows::LOAD_WITH_ALTERED_SEARCH_PATH) }
        .map(|library| Library(library.into()))
        .map_err(open_failed(path))
}

#[cfg(target_os = "linux")]
unsafe fn open(path: &Path) -> Result<Library, LoadError> {
    use libloading::os::unix;

    unsafe { unix::Library::open(Some(path), unix::RTLD_NOW | unix::RTLD_LOCAL) }
        .map(|library| Library(library.into()))
        .map_err(open_failed(path))
}

/// Opens the framework at `path` or the image of it dyld mapped at launch.
/// A framework dyld mapped from another file is an error; the process
/// already runs that CEF.
#[cfg(target_os = "macos")]
unsafe fn open(path: &Path) -> Result<Library, LoadError> {
    use libloading::os::unix;

    let mapped = macos::mapped_framework();
    let file = match &mapped {
        Some(mapped) if macos::same_file(mapped, path) => mapped.as_path(),
        Some(mapped) => {
            return Err(LoadError::AlreadyLoaded {
                loaded: mapped.clone(),
                requested: path.to_owned(),
            })
        }
        None => path,
    };

    // Lazily bound the way CEF's own framework loader opens it
    unsafe { unix::Library::open(Some(file), unix::RTLD_LAZY | unix::RTLD_LOCAL) }
        .map(|library| Library(library.into()))
        .map_err(open_failed(path))
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        ffi::{c_char, CStr, OsStr},
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
        path::{Path, PathBuf},
    };

    use crate::LIBCEF_FILE;

    extern "C" {
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_name(image_index: u32) -> *const c_char;
    }

    /// Returns the CEF framework dyld has mapped into the process (as it does
    /// at launch for an executable that links it).
    pub(super) fn mapped_framework() -> Option<PathBuf> {
        // SAFETY: `_dyld_image_count` has no preconditions
        let count = unsafe { _dyld_image_count() };
        let images = (0..count).filter_map(|index| {
            // SAFETY: any index is valid; one past the list's end (after an
            // unload for example) gives null
            let name = unsafe { _dyld_get_image_name(index) };
            (!name.is_null()).then(|| {
                // SAFETY: an image's name is a C string that lives as the image does
                let name = unsafe { CStr::from_ptr(name) };
                PathBuf::from(OsStr::from_bytes(name.to_bytes()))
            })
        });

        framework_image(images)
    }

    /// Returns the first of `images` that is a CEF framework's binary.
    pub(super) fn framework_image(images: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
        images
            .into_iter()
            .find(|image| image.ends_with(LIBCEF_FILE))
    }

    /// Returns whether `a` and `b` name one file through whatever links or
    /// `..` either path takes.
    pub(super) fn same_file(a: &Path, b: &Path) -> bool {
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crate_version_names_the_bindings_cef_version() {
        let build = env!("CARGO_PKG_VERSION")
            .split_once('+')
            .map(|(_, build)| build);
        let version = format!(
            "{}.{}.{}",
            crate::CEF_VERSION_MAJOR,
            crate::CEF_VERSION_MINOR,
            crate::CEF_VERSION_PATCH
        );

        assert_eq!(build, Some(version.as_str()));
        assert!(bindings_version().starts_with(&format!("{version}+")));
    }

    #[test]
    fn the_bindings_name_their_commit() {
        let commit = bindings_commit();

        assert!(
            commit.len() >= 7,
            "{:?} names no commit",
            bindings_version()
        );
        assert!(commit.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_mapped_framework_is_the_image_of_a_cef_framework_binary() {
        let framework = "/A.app/Contents/Frameworks/A Helper.app/Contents/MacOS/../../../\
                         Chromium Embedded Framework.framework/Chromium Embedded Framework";
        let images = [
            "/usr/lib/libSystem.B.dylib",
            "/A.app/Contents/Frameworks/Chromium Embedded Framework.framework/Libraries/libEGL.dylib",
            framework,
        ]
        .map(PathBuf::from);

        assert_eq!(
            macos::framework_image(images.clone()),
            Some(PathBuf::from(framework))
        );
        assert_eq!(macos::framework_image(images[..2].to_vec()), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn one_file_is_the_same_through_any_path_to_it() {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap();
        let through_parent = dir
            .join("..")
            .join(dir.file_name().unwrap())
            .join(exe.file_name().unwrap());

        assert!(macos::same_file(&exe, &through_parent));
        assert!(!macos::same_file(&exe, Path::new("/bin/sh")));
        assert!(!macos::same_file(&exe, &dir.join("missing")));
    }
}
