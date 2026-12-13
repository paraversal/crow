//! Mounting a file server through NetFS, as Finder's Connect to Server does. The
//! system asks for a name and password in its own window (NetAuthAgent) and can
//! keep them in the Keychain; Crow never sees either.

use std::ffi::{CStr, c_int, c_void};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use block2::{Block, RcBlock};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSMutableDictionary, NSNumber, NSString, NSURL};

/// Why nothing was mounted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountError {
    /// The user closed the system's sign-in window or share list.
    Cancelled,
    /// The system's reason.
    Failed(String),
}

type Report = Block<dyn Fn(c_int, *mut c_void, *const NSArray<NSString>)>;

#[link(name = "NetFS", kind = "framework")]
unsafe extern "C" {
    fn NetFSMountURLAsync(
        url: *const NSURL,
        mountpath: *const NSURL,
        user: *const NSString,
        passwd: *const NSString,
        open_options: *const NSMutableDictionary<NSString, AnyObject>,
        mount_options: *const NSMutableDictionary<NSString, AnyObject>,
        request_id: *mut *mut c_void,
        dispatchq: *const DispatchQueue,
        mount_report: &Report,
    ) -> c_int;
    fn NetFSMountURLCancel(request_id: *mut c_void) -> c_int;
}

static QUEUE: LazyLock<DispatchRetained<DispatchQueue>> =
    LazyLock::new(|| DispatchQueue::new("io.github.paraversal.crow.mount", DispatchQueueAttr::SERIAL));

#[derive(Default)]
struct State {
    /// The request's id, an opaque pointer; 0 until the call returns.
    id: usize,
    /// Reported or cancelled: the id must not be used any more.
    over: bool,
}

/// A mount the system is working on.
pub struct MountRequest {
    state: Arc<Mutex<State>>,
}

impl MountRequest {
    /// Stop waiting: `done` is not called. The system may still finish its current
    /// connection attempt, and holds later mounts back until it has.
    pub fn cancel(&self) {
        let id = {
            let mut state = self.state.lock().expect("the mount state is not poisoned");
            if state.over || state.id == 0 {
                return;
            }
            state.over = true;
            state.id
        };
        // SAFETY: the id came from NetFSMountURLAsync and its block has not run.
        unsafe { NetFSMountURLCancel(id as *mut c_void) };
    }
}

/// Start mounting `url` (percent-encoded). `done` gets the mount point on a
/// background queue. A server address without a share shows the system's list.
pub fn mount_url(
    url: &str,
    done: impl FnOnce(Result<PathBuf, MountError>) + Send + 'static,
) -> Result<MountRequest, MountError> {
    let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else {
        return Err(MountError::Failed("not a server address".into()));
    };
    let open_options: objc2::rc::Retained<NSMutableDictionary<NSString, AnyObject>> = NSMutableDictionary::new();
    // NetFS's keys (NetFS.h): let its sign-in window show, and allow a server on this
    // Mac (File Sharing, or a tunnel), which it refuses otherwise.
    open_options.insert(&*NSString::from_str("UIOption"), &*NSString::from_str("AllowUI"));
    open_options.insert(&*NSString::from_str("AllowLoopback"), &*NSNumber::new_bool(true));

    let state = Arc::new(Mutex::new(State::default()));
    let done = Mutex::new(Some(done));
    let reported = state.clone();
    let block = RcBlock::new(move |status: c_int, _: *mut c_void, points: *const NSArray<NSString>| {
        reported.lock().expect("the mount state is not poisoned").over = true;
        // SAFETY: NetFS passes an array of mount point strings, or null.
        let points: Vec<PathBuf> = unsafe { points.as_ref() }
            .map(|points| points.iter().map(|point| PathBuf::from(point.to_string())).collect())
            .unwrap_or_default();
        if let Some(done) = done.lock().expect("the mount callback is not poisoned").take() {
            done(outcome(status, points));
        }
    });
    let mut id = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, NetFS copies the block and retains
    // what it keeps, and the queue lives as long as the process.
    let started = unsafe {
        NetFSMountURLAsync(
            &*url,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            &*open_options,
            std::ptr::null(),
            &mut id,
            &**QUEUE,
            &block,
        )
    };
    if started != 0 {
        return Err(outcome(started, Vec::new()).err().unwrap_or(MountError::Cancelled));
    }
    state.lock().expect("the mount state is not poisoned").id = id as usize;
    Ok(MountRequest { state })
}

/// NetFS's status: 0, a positive `errno`, or a negative system or NetAuth code.
fn outcome(status: c_int, points: Vec<PathBuf>) -> Result<PathBuf, MountError> {
    // Mounting what is already mounted can say "File exists" and name the mount.
    if (status == 0 || status == libc::EEXIST)
        && let Some(point) = points.into_iter().next()
    {
        return Ok(point);
    }
    let reason = match status {
        -128 | libc::ECANCELED => return Err(MountError::Cancelled),
        0 => "nothing was mounted".to_owned(),
        // SAFETY: strerror returns a valid string for any number; it is copied at once.
        1.. => unsafe { CStr::from_ptr(libc::strerror(status)) }.to_string_lossy().into_owned(),
        -5999 => "the account isn’t allowed to sign in".to_owned(),
        -5998 | -6003 => "the server has no shared folders for you".to_owned(),
        -5997 => "the server offers no sign-in method macOS can use".to_owned(),
        -5996 => "the server offers no protocol version macOS can use".to_owned(),
        -5045 => "the password has to be changed first".to_owned(),
        -6004 => "the server doesn’t allow guests".to_owned(),
        -6600 | -6602 => format!("the server didn’t accept the connection (error {status})"),
        _ => format!("error {status}"),
    };
    Err(MountError::Failed(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_becomes_a_mount_point_or_the_systems_reason() {
        let share = || vec![PathBuf::from("/Volumes/share")];
        assert_eq!(outcome(0, share()), Ok(PathBuf::from("/Volumes/share")));
        assert_eq!(outcome(libc::EEXIST, share()), Ok(PathBuf::from("/Volumes/share")), "already mounted");
        assert_eq!(outcome(-128, Vec::new()), Err(MountError::Cancelled));
        assert_eq!(outcome(libc::EHOSTUNREACH, Vec::new()), Err(MountError::Failed("No route to host".into())));
        assert_eq!(outcome(0, Vec::new()), Err(MountError::Failed("nothing was mounted".into())));
        assert_eq!(outcome(-9999, Vec::new()), Err(MountError::Failed("error -9999".into())));
    }
}
