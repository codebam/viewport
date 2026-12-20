// SPDX-License-Identifier: GPL-3.0-or-later
//
// The lock screen this compositor draws itself, and the PAM conversation
// behind it.
//
// Two halves live here and they answer two different questions.
//
// [`Mode`] answers "what does locking mean on this machine". It used to be one
// answer — run `idle.lock_command` — and the whole of the compositor's part
// was being a correct ext-session-lock *server* for whatever that program
// turned out to be. That is still the answer when the key is set, because
// somebody who put `swaylock -f` in their config asked for swaylock and should
// keep getting it. With no key set the answer is now the shell's own lock
// screen rather than nothing at all, which is the change: a `lock` binding
// that logged "nothing to run" was a lock screen that did not exist on the
// default configuration, and a touch-only desk could lock — the lid, the idle
// deadline — and then had no way back in, because swaylock has no keyboard of
// its own and cannot reach `data/shell/osk.js`.
//
// [`Authenticator`] answers "is this the right password", and it answers it on
// a thread. That is not an optimisation. `pam_authenticate` reads a file,
// hashes with a deliberately slow KDF, and on a wrong password sleeps for up
// to two seconds inside `pam_fail_delay` before it returns; pam_sss or
// pam_krb5 talk to the network and can take much longer than that. Every one
// of those is a stall of the whole desk if it happens on the event loop —
// nothing renders, no input is read, and the lock screen the person is typing
// into stops repainting the moment they press Enter. So the attempt is posted
// to a worker and the verdict comes back through a calloop channel, the same
// arrangement the launcher's scanner and the status sampler use.
//
// The worker is one thread and takes one attempt at a time. That is also the
// rate limit: PAM's own failure delay is serialised behind it, so a script
// firing passwords at the control socket gets them checked at whatever rate
// PAM is willing to check them and not one faster.
//
// libpam is opened with `dlopen` rather than linked. Three reasons, in the
// order they matter: the compositor must still build and run on a machine
// without PAM development files, because it is the thing that draws the
// screen and refusing to start over an authentication library leaves nothing
// to log in to and fix it with; a missing libpam then fails in the safe
// direction, which is a lock screen that refuses every password rather than
// one that accepts any; and it costs no new crate in `Cargo.lock`, which
// matters here because the alternative crates all wrap the same six functions
// this file names.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::mpsc;

use viewport_ipc::request::Secret;

/// What locking means on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Run somebody else's locker. `idle.lock_command`, verbatim.
    Command(String),
    /// Draw the lock screen in the shell.
    BuiltIn,
}

impl Mode {
    /// The one answer, from the one setting.
    ///
    /// Every caller of `lock_session` goes through this — the idle deadline,
    /// the `lock` binding, the lid, the power menu's Lock row — so there is
    /// one place that decides and no way for two of them to decide
    /// differently. That was already the property `lock_session` was
    /// documented to have; this keeps it while there are two things it could
    /// mean.
    ///
    /// An empty or whitespace-only `lock_command` is the built-in screen, not
    /// a command. `"lock_command": ""` reads as "no locker" to a person
    /// writing the file, and spawning it would be a shell running the empty
    /// string once a lock.
    pub fn from_command(command: Option<&str>) -> Self {
        match command.map(str::trim).filter(|c| !c.is_empty()) {
            Some(command) => Self::Command(command.to_owned()),
            None => Self::BuiltIn,
        }
    }

    /// Whether this is the shell's own lock screen.
    pub fn is_built_in(&self) -> bool {
        matches!(self, Self::BuiltIn)
    }
}

/// What to do about a page that has lost its control connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stray {
    /// Nothing: either the page is still connected, or it is not the page that
    /// draws this compositor's lock screen.
    Leave,
    /// Withdraw what it drew and bring the page back.
    Restart,
}

/// Whether a page that has lost its control connection has to be restarted.
///
/// The socket is the only half of the built-in lock screen this compositor can
/// observe. It is how a page is told to draw one, how it says it has, and how a
/// password gets to PAM. A page that keeps painting without it is a page whose
/// next frames are whatever it likes — and the gate that decides whether to put
/// a locked session on screen (`lock_screen_is_drawing`) would go on accepting
/// them, because the last thing that page is known to have said was that it had
/// drawn a lock screen. That is the fall-through-to-the-desktop this exists to
/// stop, and the reason the answer is "restart" rather than "carry on": a page
/// nobody can talk to cannot be asked to draw again, and cannot unlock.
///
/// Everything the decision rests on is a fact about *which* page this is:
///
/// * Only the desktop page draws the built-in lock screen, so a `--url` page on
///   another monitor has no connection of the lock's to lose.
/// * Only a lock this compositor owns is drawn out of a shell's buffer; an
///   `ext-session-lock-v1` locker has surfaces of its own.
/// * `drawn` is the proof the page was connected once — `session.lock.drawn`
///   can only have arrived down that socket. A page that never said it had
///   drawn is already black, and restarting it would tell nobody anything new.
pub fn stray_shell(
    locked: bool,
    lock_owned_by_shell: bool,
    desktop: bool,
    drawn: bool,
    connected: bool,
) -> Stray {
    if !desktop || !(locked && lock_owned_by_shell) || !drawn || connected {
        return Stray::Leave;
    }
    Stray::Restart
}

/// One password, and which lock it was typed at.
pub struct Attempt {
    pub generation: u64,
    pub password: Secret,
}

/// What PAM said.
#[derive(Debug, Clone)]
pub struct Verdict {
    pub generation: u64,
    pub ok: bool,
    /// PAM's own words, for a refusal that is not simply a wrong password —
    /// an expired account, a locked one, a module that could not be reached.
    pub message: Option<String>,
}

/// The half of the authenticator the event loop talks to.
#[derive(Default)]
pub struct Authenticator {
    /// The worker's mailbox, once there is a worker. Absent where the thread
    /// could not be started, which [`Authenticator::online`] reports and the
    /// lock screen says out loud.
    mailbox: Option<mpsc::Sender<Attempt>>,
}

impl Authenticator {
    /// Start the thread, delivering its verdicts through `sink`.
    ///
    /// Started once at boot rather than at the first lock, and deliberately:
    /// a thread that has to be spawned while the screen is being locked is a
    /// thread that can fail to spawn while the screen is being locked, and the
    /// person is by then looking at a password box. Starting it early makes
    /// [`online`](Self::online) a fact the lock screen can be told at the
    /// moment it is drawn.
    ///
    /// The thread costs a stack and nothing else until something is posted to
    /// it: libpam is not opened until the first attempt, so a session that is
    /// never locked never loads it.
    pub fn start(
        &mut self,
        sink: smithay::reexports::calloop::channel::Sender<Verdict>,
    ) -> std::io::Result<()> {
        let (sender, attempts) = mpsc::channel::<Attempt>();
        std::thread::Builder::new()
            .name("viewport-auth".to_owned())
            .spawn(move || {
                // Read once, at birth. Both are session constants and both
                // want the environment, which this thread should touch as
                // little as it can while the compositor's other threads are
                // live: see the note about `environ` in `apply_config`.
                let user = current_user();
                let service = service_name();
                let mut pam = None;
                for attempt in attempts {
                    let verdict = match user.as_deref() {
                        Some(user) => {
                            // Opened on the first attempt and kept: dlopen of
                            // a library already mapped is cheap, but the log
                            // line about it failing is not something to print
                            // once a keystroke.
                            let library = pam.get_or_insert_with(Library::open);
                            match library.as_ref() {
                                Ok(library) => {
                                    authenticate(library, &service, user, &attempt.password)
                                }
                                Err(e) => Err(e.clone()),
                            }
                        }
                        // No user to authenticate as. Refused rather than
                        // guessed at: `pam_start` with a wrong name asks the
                        // stack about somebody else's account.
                        None => Err("there is no user to authenticate".to_owned()),
                    };
                    let verdict = Verdict {
                        generation: attempt.generation,
                        ok: verdict.is_ok(),
                        message: verdict.err(),
                    };
                    if sink.send(verdict).is_err() {
                        // A closed channel is the compositor going away.
                        return;
                    }
                }
            })?;
        self.mailbox = Some(sender);
        Ok(())
    }

    /// Whether there is a worker to ask.
    ///
    /// False is a lock screen that cannot be unlocked from the front. It is
    /// still a lock screen — see the module comment on which direction to fail
    /// in — and the page is told so it can say so.
    pub fn online(&self) -> bool {
        self.mailbox.is_some()
    }

    /// Hand an attempt to the thread.
    ///
    /// Returns false when there is nobody to hand it to, so the caller can
    /// answer the page rather than leaving it waiting for a verdict that will
    /// never come.
    pub fn ask(&self, attempt: Attempt) -> bool {
        match self.mailbox.as_ref() {
            Some(mailbox) => mailbox.send(attempt).is_ok(),
            None => false,
        }
    }
}

/// Which PAM service to authenticate against.
///
/// `viewport` if the system has a policy for this compositor by name, and
/// `login` otherwise. The name decides which stack runs, so getting it wrong
/// is not a detail: a service with no file is handled by `/etc/pam.d/other`,
/// which on a correctly configured system denies everything — a lock screen
/// that never opens — and on a badly configured one permits everything, which
/// is worse. Falling back to `login`, which every distribution ships and which
/// authenticates a local user against the local password, avoids both.
///
/// `$VIEWPORT_PAM_SERVICE` overrides it, for the machine whose stack is
/// somewhere else entirely.
fn service_name() -> String {
    if let Some(asked) = std::env::var_os("VIEWPORT_PAM_SERVICE") {
        return asked.to_string_lossy().into_owned();
    }
    if std::path::Path::new("/etc/pam.d/viewport").exists() {
        return "viewport".to_owned();
    }
    "login".to_owned()
}

/// The name of the user this compositor is running as.
///
/// From the password database rather than from `$USER`, which is inherited and
/// can say anything. Authenticating the name in the environment rather than the
/// name behind the uid would let a session started with `USER=root viewport`
/// ask the stack about root's password — and, worse, let a correct root
/// password unlock somebody else's screen.
fn current_user() -> Option<String> {
    // SAFETY: `getpwuid_r` writes into the buffer it is given and reports the
    // overflow rather than running past it. The `passwd` it fills points into
    // that same buffer, which outlives the read below.
    unsafe {
        let uid = libc::getuid();
        let mut passwd: libc::passwd = std::mem::zeroed();
        let mut buffer = vec![0_i8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let code = libc::getpwuid_r(
            uid,
            &mut passwd,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        );
        if code != 0 || result.is_null() || passwd.pw_name.is_null() {
            return None;
        }
        CStr::from_ptr(passwd.pw_name)
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

// The PAM constants this file uses. Named here rather than pulled from a
// binding crate, because they are ABI and have not moved in twenty years.
const PAM_SUCCESS: c_int = 0;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;
/// libpam's documented maximum conversation batch. Checking it before the
/// allocation also makes every conversion and pointer offset below bounded.
const PAM_MAX_NUM_MSG: c_int = 32;
/// Refuse an empty password outright rather than letting a module decide that
/// a blank one is fine. A lock screen where Enter is the password is not one.
const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;
/// Refresh the credentials rather than granting new ones: this session already
/// exists and is only being handed back to the person who left it. Kerberos
/// and friends want to hear about that; `PAM_ESTABLISH_CRED` would be a lie.
const PAM_REFRESH_CRED: c_int = 0x0010;

#[repr(C)]
struct PamMessage {
    style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<
        unsafe extern "C" fn(
            c_int,
            *const *const PamMessage,
            *mut *mut PamResponse,
            *mut c_void,
        ) -> c_int,
    >,
    appdata: *mut c_void,
}

// The six signatures, from `<security/pam_appl.h>`. Named rather than written
// inline because each one is transmuted from a `dlsym` result, and a transmute
// to an inferred function type is a way to get the ABI wrong in silence.
type PamStart =
    unsafe extern "C" fn(*const c_char, *const c_char, *const PamConv, *mut *mut c_void) -> c_int;
type PamCall = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type PamStrerror = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;

/// libpam, opened at runtime.
///
/// The handle is deliberately never closed. `dlclose` on a library whose
/// modules have registered atexit handlers and thread-local state is a way to
/// crash at exit, and this process opens it once and keeps it for its life.
struct Library {
    start: PamStart,
    authenticate: PamCall,
    acct_mgmt: PamCall,
    setcred: PamCall,
    end: PamCall,
    strerror: PamStrerror,
}

// SAFETY: function pointers into a library that is never unloaded. Nothing
// here is a handle to per-thread state; the `pam_handle_t` that is one never
// leaves the thread that made it.
unsafe impl Send for Library {}

/// Turn a `dlerror()` return value into an owned message without
/// dereferencing a null pointer.
///
/// # Safety
///
/// `err` must be either null or a valid NUL-terminated C string.
unsafe fn dlerror_string(err: *const c_char) -> String {
    if err.is_null() {
        "unknown error".to_owned()
    } else {
        // SAFETY: checked non-null above; caller guarantees NUL termination.
        unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Overwrite a NUL-terminated C string's bytes with zeros without letting the
/// compiler elide the wipe before `free`.
///
/// # Safety
///
/// `ptr` must be a valid, writable, NUL-terminated C string.
unsafe fn zero_cstr(ptr: *mut c_char) {
    // SAFETY: caller guarantees `ptr` is a valid writable NUL-terminated string.
    unsafe {
        let len = libc::strlen(ptr);
        for i in 0..len {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Wipe an owned byte buffer without letting the compiler elide the writes.
fn zero_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: every pointer comes from this live, exclusively borrowed slice.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Zero and free previously populated response strings (`0..filled`) and the
/// outer `calloc`'d response array.
///
/// # Safety
///
/// `array` must have been allocated with `calloc` for at least `filled`
/// `PamResponse` slots, and every non-null `resp` in `0..filled` must be a
/// `malloc`/`strdup` allocation holding a NUL-terminated C string.
unsafe fn free_responses(array: *mut PamResponse, filled: isize) {
    // SAFETY: caller guarantees `array` and each non-null `resp` satisfy the
    // ownership contract above.
    unsafe {
        for prev in 0..filled {
            let resp = (*array.offset(prev)).resp;
            if !resp.is_null() {
                zero_cstr(resp);
                libc::free(resp.cast());
            }
        }
        libc::free(array.cast());
    }
}

/// The C copy handed to PAM, wiped by its owner on every return and unwind.
/// On paths that reach `pam_end`, the wipe runs as `authenticate` returns,
/// after that call; validation and `pam_start` failures take the same guard.
struct PasswordC(CString);

impl PasswordC {
    fn new(password: &str) -> Result<Self, Vec<u8>> {
        CString::new(password).map(Self).map_err(|error| {
            // `CString::new` has already copied the password into this error.
            // Return only the wiped bytes rather than leaving them in NulError.
            let mut bytes = error.into_vec();
            zero_bytes(&mut bytes);
            bytes
        })
    }

    fn wipe(&mut self) {
        // SAFETY: this CString is live and exclusively borrowed, and its NUL
        // terminator is intact until this wipe begins.
        unsafe { zero_cstr(self.0.as_ptr() as *mut c_char) }
    }
}

impl Drop for PasswordC {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl Library {
    fn open() -> Result<Self, String> {
        // SAFETY: a plain dlopen/dlsym of a library by soname. Every symbol is
        // checked for null before it is transmuted, and the signatures below
        // are `<security/pam_appl.h>`'s.
        unsafe {
            let handle = libc::dlopen(
                c"libpam.so.0".as_ptr(),
                // Global, because a PAM module loaded by the stack resolves
                // `pam_get_item` and friends against whatever is already in
                // the process. Loaded locally, a module that does not link
                // libpam itself fails to resolve and the whole stack errors.
                libc::RTLD_NOW | libc::RTLD_GLOBAL,
            );
            if handle.is_null() {
                let reason = dlerror_string(libc::dlerror());
                return Err(format!(
                    "libpam.so.0 could not be loaded, so no password can be checked: {reason}"
                ));
            }
            let symbol = |name: &CStr| -> Result<*mut c_void, String> {
                let found = libc::dlsym(handle, name.as_ptr());
                if found.is_null() {
                    return Err(format!(
                        "libpam.so.0 has no {}, so no password can be checked",
                        name.to_string_lossy()
                    ));
                }
                Ok(found)
            };
            Ok(Self {
                start: std::mem::transmute::<*mut c_void, PamStart>(symbol(c"pam_start")?),
                authenticate: std::mem::transmute::<*mut c_void, PamCall>(symbol(
                    c"pam_authenticate",
                )?),
                acct_mgmt: std::mem::transmute::<*mut c_void, PamCall>(symbol(c"pam_acct_mgmt")?),
                setcred: std::mem::transmute::<*mut c_void, PamCall>(symbol(c"pam_setcred")?),
                end: std::mem::transmute::<*mut c_void, PamCall>(symbol(c"pam_end")?),
                strerror: std::mem::transmute::<*mut c_void, PamStrerror>(symbol(c"pam_strerror")?),
            })
        }
    }
}

/// The conversation function PAM calls to ask for the password.
///
/// `appdata` is a `*const CString` owned by the frame below, which outlives
/// every call: PAM only calls this from inside `pam_authenticate`.
///
/// Every prompt gets the same answer, which is what a lock screen can offer —
/// there is one box and it was filled in before PAM was asked anything. A
/// stack that asks two different questions (a password and then a one-time
/// code) therefore cannot be satisfied here, and fails rather than being
/// half-answered.
///
/// # Safety
///
/// Called by libpam with the ABI in `<security/pam_appl.h>`.
unsafe extern "C" fn converse(
    count: c_int,
    messages: *const *const PamMessage,
    responses: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    // A panic must not unwind into libpam: unwinding through a C frame is
    // undefined behaviour, and this is the one extern "C" callback in the
    // process without the barrier the three engine callbacks all have. The
    // response array is only handed to PAM on the success path, so a panic
    // before that leaks it at worst and fails the conversation cleanly.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if count <= 0
            || count > PAM_MAX_NUM_MSG
            || messages.is_null()
            || responses.is_null()
            || appdata.is_null()
        {
            return PAM_CONV_ERR;
        }
        // SAFETY: the contract above.
        unsafe {
            let password = &*(appdata as *const CString);

            // calloc rather than a Rust allocation: PAM frees this array with
            // `free`, and every string in it with `free`, whatever happens next.
            // Handing it something Rust allocated is a heap corruption that shows
            // up somewhere else entirely.
            let array = libc::calloc(count as usize, std::mem::size_of::<PamResponse>())
                as *mut PamResponse;
            if array.is_null() {
                return PAM_BUF_ERR;
            }

            for at in 0..count as isize {
                let message = *messages.offset(at);
                if message.is_null() {
                    continue;
                }
                let slot = array.offset(at);
                match (*message).style {
                    PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                        let copy = libc::strdup(password.as_ptr());
                        if copy.is_null() {
                            free_responses(array, at);
                            return PAM_BUF_ERR;
                        }
                        (*slot).resp = copy;
                    }
                    // An error or a notice. PAM wants the slot left empty; the
                    // text is picked up from `pam_strerror` on the way out if the
                    // attempt fails, so nothing is lost by not reading it here.
                    _ => (*slot).resp = std::ptr::null_mut(),
                }
                (*slot).retcode = 0;
            }
            *responses = array;
            PAM_SUCCESS
        }
    }));
    match result {
        Ok(code) => code,
        Err(_) => {
            tracing::error!("the PAM conversation panicked");
            PAM_CONV_ERR
        }
    }
}

/// One whole PAM conversation, start to end.
///
/// Three calls rather than one, and the second is the one people leave out:
///
/// * `pam_authenticate` — is this the password.
/// * `pam_acct_mgmt` — *and is this account still allowed to log in*. An
///   expired password, a disabled account or a time restriction all pass
///   authentication and fail here, and a lock screen that skips it unlocks a
///   session the administrator has already ended.
/// * `pam_setcred(PAM_REFRESH_CRED)` — renew whatever ticket the stack keeps.
///   A failure is logged and not fatal: the password was right, and refusing
///   to unlock over an unrenewable Kerberos ticket would leave somebody locked
///   out of their own running session.
///
/// `Ok` is "unlock the session". `Err` carries the sentence to put on the lock
/// screen, which is PAM's own wherever there is one.
fn authenticate(
    library: &Library,
    service: &str,
    user: &str,
    password: &Secret,
) -> Result<(), String> {
    // The flag passed to pam_authenticate below asks modules to reject an
    // empty token; it is not an application-side guarantee. Fail closed here,
    // before any module gets to apply a more permissive policy of its own.
    if password.expose().is_empty() {
        return Err("an empty password cannot unlock this session".to_owned());
    }

    let (Ok(service_c), Ok(user_c), Ok(password_c)) = (
        CString::new(service),
        CString::new(user),
        PasswordC::new(password.expose()),
    ) else {
        // An interior NUL. In the password it is somebody pasting a binary
        // file into the box; there is no way to hand it to a C API, and no
        // password with a NUL in it was ever set by `passwd` either.
        return Err("that is not a password this machine could have".to_owned());
    };

    let conversation = PamConv {
        conv: Some(converse),
        appdata: (&password_c.0 as *const CString) as *mut c_void,
    };
    let mut handle: *mut c_void = std::ptr::null_mut();

    // SAFETY: the four calls below are the documented sequence, on a handle
    // this function owns from `pam_start` to `pam_end` and never shares. The
    // conversation's `appdata` points at `password_c`, which lives until the
    // end of this frame — past `pam_end`, which is the last call that could
    // reach it.
    unsafe {
        let code = (library.start)(
            service_c.as_ptr(),
            user_c.as_ptr(),
            &conversation,
            &mut handle,
        );
        if code != PAM_SUCCESS || handle.is_null() {
            // `pam_strerror` needs a handle and there may not be one, so this
            // is the one message that is ours rather than PAM's.
            return Err(format!("the {service} PAM stack could not be started"));
        }

        let say = |code: c_int| -> String {
            let text = (library.strerror)(handle, code);
            if text.is_null() {
                return format!("PAM returned {code}");
            }
            CStr::from_ptr(text).to_string_lossy().into_owned()
        };

        let code = (library.authenticate)(handle, PAM_DISALLOW_NULL_AUTHTOK);
        if code != PAM_SUCCESS {
            let message = say(code);
            (library.end)(handle, code);
            return Err(message);
        }

        let code = (library.acct_mgmt)(handle, PAM_DISALLOW_NULL_AUTHTOK);
        if code != PAM_SUCCESS {
            let message = say(code);
            (library.end)(handle, code);
            return Err(message);
        }

        let code = (library.setcred)(handle, PAM_REFRESH_CRED);
        if code != PAM_SUCCESS {
            tracing::warn!(
                "lock: the password was right but the credentials could not be \
                 refreshed ({}). Unlocking anyway — a session its own user \
                 cannot get back into is the worse failure.",
                say(code)
            );
        }

        (library.end)(handle, PAM_SUCCESS);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

    const PASSWORD_LEN: usize = 7;
    static PASSWORD_WATCHED_PTR: AtomicUsize = AtomicUsize::new(0);
    static PASSWORD_OBSERVED_READY: AtomicBool = AtomicBool::new(false);
    static PASSWORD_OBSERVED_BYTES: [AtomicU8; PASSWORD_LEN] = [
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
    ];

    /// Capture the C password at its deallocation boundary instead of reading
    /// it after free. `pam_start` below selects the one allocation to watch.
    struct PasswordDropObserver;

    unsafe impl GlobalAlloc for PasswordDropObserver {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller upholds `GlobalAlloc::alloc`'s layout contract.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if PASSWORD_WATCHED_PTR.load(Ordering::Relaxed) == ptr as usize
                && layout.size() >= PASSWORD_LEN
            {
                for (index, observed) in PASSWORD_OBSERVED_BYTES.iter().enumerate() {
                    // SAFETY: this live allocation is at least PASSWORD_LEN bytes,
                    // and the system allocator has not reclaimed it yet.
                    observed.store(unsafe { ptr.add(index).read() }, Ordering::Relaxed);
                }
                PASSWORD_WATCHED_PTR.store(0, Ordering::Relaxed);
                PASSWORD_OBSERVED_READY.store(true, Ordering::Release);
            }
            // SAFETY: `ptr` and `layout` are the pair passed to this allocator.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: PasswordDropObserver = PasswordDropObserver;

    fn observed_password_bytes() -> [u8; PASSWORD_LEN] {
        std::array::from_fn(|index| PASSWORD_OBSERVED_BYTES[index].load(Ordering::Relaxed))
    }

    /// The one setting, and what each shape of it means.
    #[test]
    fn an_absent_lock_command_is_the_built_in_screen() {
        assert_eq!(Mode::from_command(None), Mode::BuiltIn);
        assert_eq!(
            Mode::from_command(Some("swaylock -f")),
            Mode::Command("swaylock -f".to_owned())
        );
    }

    /// `"lock_command": ""` is not a command to run.
    ///
    /// Spawning it would be a shell started once per lock to run nothing,
    /// while the screen showed the desktop — a session that reports itself
    /// locked and is not.
    #[test]
    fn an_empty_lock_command_is_not_a_locker() {
        assert_eq!(Mode::from_command(Some("")), Mode::BuiltIn);
        assert_eq!(Mode::from_command(Some("   ")), Mode::BuiltIn);
    }

    /// A lock screen whose page loses its control socket is withdrawn and the
    /// page brought back — and the lock is never released by any of it.
    ///
    /// The sequence is the one a disconnect produces, replayed from the state
    /// the compositor holds: the desktop page is up, it has drawn the lock
    /// screen it was asked for, and then the socket goes. Killing the page is
    /// the way past a lock screen, so a page that cannot be told anything and
    /// cannot ask PAM for a verdict must not go on being drawn as one.
    #[test]
    fn a_page_that_loses_its_socket_stops_being_the_lock_screen() {
        // Connected, drawn, under a lock this compositor owns: nothing to do.
        assert_eq!(stray_shell(true, true, true, true, true), Stray::Leave);

        // The connection drops. Whatever it paints now is not known to be a
        // lock screen, and it cannot say so either.
        assert_eq!(
            stray_shell(true, true, true, true, false),
            Stray::Restart,
            "a disconnected page must be withdrawn and restarted"
        );

        // Withdrawn and restarted: `drawn` is cleared, so the next tick does
        // not kill the replacement before it has had a chance to draw.
        assert_eq!(stray_shell(true, true, true, false, false), Stray::Leave);
    }

    /// Nothing but the page that draws this compositor's lock screen is the
    /// subject of that decision.
    #[test]
    fn only_the_desktop_page_of_an_owned_lock_is_restarted() {
        // A page-only shell on another monitor: the lock screen is not drawn
        // out of its buffer, and restarting it would withdraw nothing.
        assert_eq!(stray_shell(true, true, false, true, false), Stray::Leave);
        // An `ext-session-lock-v1` locker holds the session; the shell is not
        // the lock screen and is not this compositor's to restart over one.
        assert_eq!(stray_shell(true, false, true, true, false), Stray::Leave);
        // Unlocked: a page that has lost its socket is a fault, but it is not
        // a lock screen that has to fail closed, and restarting on it would be
        // a new policy rather than this one.
        assert_eq!(stray_shell(false, true, true, true, false), Stray::Leave);
        assert_eq!(stray_shell(false, false, true, true, false), Stray::Leave);
    }

    /// A password must not be printable by accident.
    #[test]
    fn a_password_does_not_print_itself() {
        let secret = Secret("hunter2".to_owned());
        assert_eq!(format!("{secret:?}"), "<secret>");
        assert!(!format!("{secret:?}").contains("hunter2"));
        assert_eq!(secret.expose(), "hunter2");
    }

    /// And not through the request that carries it either, which is the shape
    /// `apply`'s refusal lines actually print.
    #[test]
    fn a_refused_unlock_does_not_print_the_password() {
        let request = viewport_ipc::Request::SessionUnlock {
            generation: 7,
            password: Secret("hunter2".to_owned()),
        };
        let printed = format!("{request:?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("<secret>"), "{printed}");
    }

    /// The PAM conversation answers every prompt with the one password, and
    /// refuses to talk through a null hand. Called directly rather than
    /// through libpam so the response array's ownership can be checked: it is
    /// calloc'd because PAM frees it with `free`, whatever happens next.
    #[test]
    fn the_pam_conversation_answers_with_the_one_password() {
        let password = CString::new("hunter2").unwrap();
        let prompt = PamMessage {
            style: PAM_PROMPT_ECHO_OFF,
            msg: c"Password:".as_ptr(),
        };
        let messages: [*const PamMessage; 1] = [&prompt];
        let mut responses: *mut PamResponse = std::ptr::null_mut();
        // SAFETY: `prompt` outlives the call, `responses` points at writable
        // space, and `password` is a real `CString` — exactly the contract
        // libpam calls this under.
        let outcome = unsafe {
            converse(
                1,
                messages.as_ptr(),
                &mut responses,
                &password as *const CString as *mut c_void,
            )
        };
        assert_eq!(outcome, PAM_SUCCESS);
        assert!(!responses.is_null());
        // SAFETY: `converse` filled the array and its strings with calloc and
        // strdup, so `free` is what frees them — the same as PAM would.
        unsafe {
            assert_eq!((*responses).retcode, 0);
            assert_eq!(CStr::from_ptr((*responses).resp), c"hunter2");
            libc::free((*responses).resp.cast());
            libc::free(responses.cast());
        }

        // A null hand is refused before anything is allocated or answered.
        // SAFETY: null pointers are exactly what this path checks.
        assert_eq!(
            unsafe {
                converse(
                    0,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            PAM_CONV_ERR
        );
    }

    /// Invalid counts and null hands fail before any pointer is followed or an
    /// answer is allocated. Use valid pointers wherever one argument is not
    /// under test so each rejection names its own precondition.
    #[test]
    fn invalid_conversation_arguments_are_refused_without_answers() {
        let password = CString::new("hunter2").unwrap();
        let prompt = PamMessage {
            style: PAM_PROMPT_ECHO_OFF,
            msg: c"Password:".as_ptr(),
        };
        let messages: [*const PamMessage; 1] = [&prompt];
        let appdata = &password as *const CString as *mut c_void;
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        // SAFETY: every call supplies valid storage for the arguments that are
        // not deliberately null; the callback must reject the invalid one.
        unsafe {
            assert_eq!(
                converse(1, std::ptr::null(), &mut responses, appdata),
                PAM_CONV_ERR
            );
            assert_eq!(
                converse(1, messages.as_ptr(), std::ptr::null_mut(), appdata),
                PAM_CONV_ERR
            );
            assert_eq!(
                converse(1, messages.as_ptr(), &mut responses, std::ptr::null_mut()),
                PAM_CONV_ERR
            );
            for count in [0, -1] {
                assert_eq!(
                    converse(count, messages.as_ptr(), &mut responses, appdata),
                    PAM_CONV_ERR
                );
            }
        }
        assert!(responses.is_null());
    }

    /// A mixed PAM batch owns one response slot per question, including empty
    /// slots for notices and null messages. Every prompt receives its own
    /// C-allocated copy, and cleanup visits each allocation exactly once.
    #[test]
    fn a_multi_question_conversation_has_independent_complete_responses() {
        const PAM_ERROR_MSG: c_int = 3;
        const PAM_TEXT_INFO: c_int = 4;

        let password = CString::new("hunter2").unwrap();
        let prompts = [
            PamMessage {
                style: PAM_PROMPT_ECHO_OFF,
                msg: c"Password:".as_ptr(),
            },
            PamMessage {
                style: PAM_ERROR_MSG,
                msg: c"first factor failed".as_ptr(),
            },
            PamMessage {
                style: PAM_PROMPT_ECHO_ON,
                msg: c"One-time code:".as_ptr(),
            },
            PamMessage {
                style: PAM_TEXT_INFO,
                msg: c"try again".as_ptr(),
            },
        ];
        let messages = [
            &prompts[0] as *const PamMessage,
            &prompts[1] as *const PamMessage,
            std::ptr::null(),
            &prompts[2] as *const PamMessage,
            &prompts[3] as *const PamMessage,
        ];
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        // SAFETY: all five message slots and the output pointer are valid for
        // the call, and `password` outlives it as libpam requires.
        let outcome = unsafe {
            converse(
                messages.len() as c_int,
                messages.as_ptr(),
                &mut responses,
                &password as *const CString as *mut c_void,
            )
        };
        assert_eq!(outcome, PAM_SUCCESS);
        assert!(!responses.is_null());

        // SAFETY: a successful conversation returned `messages.len()` slots.
        // Inspect them before handing the whole allocation to its one cleanup.
        unsafe {
            for at in [0_isize, 3] {
                let response = &*responses.offset(at);
                assert_eq!(CStr::from_ptr(response.resp), c"hunter2");
                assert_eq!(response.retcode, 0);
            }
            assert_ne!((*responses).resp, (*responses.offset(3)).resp);
            for at in [1_isize, 2, 4] {
                let response = &*responses.offset(at);
                assert!(response.resp.is_null());
                assert_eq!(response.retcode, 0);
            }
            free_responses(responses, messages.len() as isize);
        }
    }

    /// Empty is still a C string: the response pointer must not be confused
    /// with allocation failure merely because its first byte is the NUL.
    #[test]
    fn an_empty_password_has_a_present_but_empty_c_response() {
        let password = CString::new("").unwrap();
        let prompt = PamMessage {
            style: PAM_PROMPT_ECHO_OFF,
            msg: c"Password:".as_ptr(),
        };
        let messages: [*const PamMessage; 1] = [&prompt];
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        // SAFETY: the prompt, output slot and password satisfy the callback's
        // contract. A successful response is cleaned up with its C allocator.
        unsafe {
            assert_eq!(
                converse(
                    1,
                    messages.as_ptr(),
                    &mut responses,
                    &password as *const CString as *mut c_void,
                ),
                PAM_SUCCESS
            );
            assert!(!responses.is_null());
            assert!(!(*responses).resp.is_null());
            assert_eq!(CStr::from_ptr((*responses).resp), c"");
            free_responses(responses, 1);
        }
    }

    /// libpam's PAM_MAX_NUM_MSG is 32. Larger batches are malformed and must
    /// be refused before they turn into an attacker-sized allocation and walk.
    #[test]
    fn an_excessive_prompt_count_is_refused_before_allocation() {
        let password = CString::new("hunter2").unwrap();
        let prompts: Vec<PamMessage> = (0..33)
            .map(|_| PamMessage {
                style: 3, // PAM_ERROR_MSG: no response string to allocate.
                msg: c"notice".as_ptr(),
            })
            .collect();
        let messages: Vec<*const PamMessage> = prompts
            .iter()
            .map(|prompt| prompt as *const PamMessage)
            .collect();
        let mut responses: *mut PamResponse = std::ptr::null_mut();

        // The documented maximum itself remains valid.
        // SAFETY: the arrays have more than enough entries for this call, and
        // the successful response is reclaimed immediately below.
        assert_eq!(
            unsafe {
                converse(
                    PAM_MAX_NUM_MSG,
                    messages.as_ptr(),
                    &mut responses,
                    &password as *const CString as *mut c_void,
                )
            },
            PAM_SUCCESS
        );
        // SAFETY: the boundary call returned 32 calloc'd notice slots.
        unsafe { free_responses(responses, PAM_MAX_NUM_MSG as isize) };
        responses = std::ptr::null_mut();

        // SAFETY: the arrays really have 33 entries, so this also demonstrates
        // that the count itself, not a short messages array, is rejected.
        let outcome = unsafe {
            converse(
                messages.len() as c_int,
                messages.as_ptr(),
                &mut responses,
                &password as *const CString as *mut c_void,
            )
        };
        if outcome == PAM_SUCCESS {
            // SAFETY: this is the old successful result; clean it up before
            // asserting the required refusal so the red regression has no leak.
            unsafe { free_responses(responses, messages.len() as isize) };
            responses = std::ptr::null_mut();
        }
        assert_eq!(outcome, PAM_CONV_ERR);
        assert!(responses.is_null());

        // A huge count must take the same early exit, without first attempting
        // a near-address-space-sized calloc or walking beyond this short array.
        // SAFETY: the rejection above is count-only and happens before the
        // messages pointer is dereferenced or used for pointer arithmetic.
        assert_eq!(
            unsafe {
                converse(
                    c_int::MAX,
                    messages.as_ptr(),
                    &mut responses,
                    &password as *const CString as *mut c_void,
                )
            },
            PAM_CONV_ERR
        );
        assert!(responses.is_null());
    }

    static PAM_START_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    unsafe extern "C" fn counting_pam_start(
        _service: *const c_char,
        _user: *const c_char,
        _conversation: *const PamConv,
        _handle: *mut *mut c_void,
    ) -> c_int {
        PAM_START_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        PAM_CONV_ERR
    }

    unsafe extern "C" fn unused_pam_call(_handle: *mut c_void, _flags: c_int) -> c_int {
        PAM_CONV_ERR
    }

    unsafe extern "C" fn unused_pam_strerror(_handle: *mut c_void, _code: c_int) -> *const c_char {
        std::ptr::null()
    }

    fn library_that_counts_start_calls() -> Library {
        Library {
            start: counting_pam_start,
            authenticate: unused_pam_call,
            acct_mgmt: unused_pam_call,
            setcred: unused_pam_call,
            end: unused_pam_call,
            strerror: unused_pam_strerror,
        }
    }

    const MOCK_START_FAILURE: usize = 0;
    const MOCK_AUTH_FAILURE: usize = 1;
    const MOCK_ACCOUNT_FAILURE: usize = 2;
    const MOCK_SUCCESS: usize = 3;
    static MOCK_OUTCOME: AtomicUsize = AtomicUsize::new(MOCK_SUCCESS);
    static PASSWORD_END_CALLS: AtomicUsize = AtomicUsize::new(0);
    static PASSWORD_INTACT_AT_END: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn observing_pam_start(
        _service: *const c_char,
        _user: *const c_char,
        conversation: *const PamConv,
        handle: *mut *mut c_void,
    ) -> c_int {
        // SAFETY: `authenticate` supplies a live conversation, its PasswordC,
        // and writable handle storage for the duration of this call.
        let password = unsafe {
            let conversation = &*conversation;
            &*(conversation.appdata as *const CString)
        };
        PASSWORD_WATCHED_PTR.store(password.as_ptr() as usize, Ordering::Relaxed);
        // The mocks never dereference the handle; non-null is all they need.
        unsafe { *handle = std::ptr::dangling_mut::<c_void>() };
        if MOCK_OUTCOME.load(Ordering::Relaxed) == MOCK_START_FAILURE {
            PAM_CONV_ERR
        } else {
            PAM_SUCCESS
        }
    }

    unsafe extern "C" fn observing_pam_end(_handle: *mut c_void, _status: c_int) -> c_int {
        let ptr = PASSWORD_WATCHED_PTR.load(Ordering::Relaxed) as *const u8;
        if !ptr.is_null() {
            // SAFETY: pam_end runs before PasswordC's owner returns and frees
            // this watched allocation. Never panic across this C ABI boundary.
            let intact = unsafe { std::slice::from_raw_parts(ptr, PASSWORD_LEN) == b"hunter2" };
            PASSWORD_INTACT_AT_END.store(intact, Ordering::Relaxed);
        }
        PASSWORD_END_CALLS.fetch_add(1, Ordering::Relaxed);
        PAM_SUCCESS
    }

    unsafe extern "C" fn mock_pam_authenticate(_handle: *mut c_void, _flags: c_int) -> c_int {
        if MOCK_OUTCOME.load(Ordering::Relaxed) == MOCK_AUTH_FAILURE {
            PAM_CONV_ERR
        } else {
            PAM_SUCCESS
        }
    }

    unsafe extern "C" fn mock_pam_account(_handle: *mut c_void, _flags: c_int) -> c_int {
        if MOCK_OUTCOME.load(Ordering::Relaxed) == MOCK_ACCOUNT_FAILURE {
            PAM_CONV_ERR
        } else {
            PAM_SUCCESS
        }
    }

    unsafe extern "C" fn successful_pam_call(_handle: *mut c_void, _flags: c_int) -> c_int {
        PAM_SUCCESS
    }

    unsafe extern "C" fn mock_pam_strerror(_handle: *mut c_void, _code: c_int) -> *const c_char {
        c"mock PAM refusal".as_ptr()
    }

    fn mock_library() -> Library {
        Library {
            start: observing_pam_start,
            authenticate: mock_pam_authenticate,
            acct_mgmt: mock_pam_account,
            setcred: successful_pam_call,
            end: observing_pam_end,
            strerror: mock_pam_strerror,
        }
    }

    #[test]
    fn password_c_is_wiped_after_every_pam_exit_path() {
        for outcome in [
            MOCK_START_FAILURE,
            MOCK_AUTH_FAILURE,
            MOCK_ACCOUNT_FAILURE,
            MOCK_SUCCESS,
        ] {
            for observed in &PASSWORD_OBSERVED_BYTES {
                observed.store(0, Ordering::Relaxed);
            }
            PASSWORD_WATCHED_PTR.store(0, Ordering::Relaxed);
            PASSWORD_OBSERVED_READY.store(false, Ordering::Relaxed);
            PASSWORD_END_CALLS.store(0, Ordering::Relaxed);
            PASSWORD_INTACT_AT_END.store(false, Ordering::Relaxed);
            MOCK_OUTCOME.store(outcome, Ordering::Relaxed);

            let result = authenticate(
                &mock_library(),
                "login",
                "user",
                &Secret("hunter2".to_owned()),
            );
            match outcome {
                MOCK_START_FAILURE => assert_eq!(
                    result,
                    Err("the login PAM stack could not be started".to_owned())
                ),
                MOCK_AUTH_FAILURE | MOCK_ACCOUNT_FAILURE => {
                    assert_eq!(result, Err("mock PAM refusal".to_owned()));
                }
                MOCK_SUCCESS => assert_eq!(result, Ok(())),
                _ => unreachable!(),
            }

            let expected_end_calls = usize::from(outcome != MOCK_START_FAILURE);
            assert_eq!(
                PASSWORD_END_CALLS.load(Ordering::Relaxed),
                expected_end_calls
            );
            assert_eq!(
                PASSWORD_INTACT_AT_END.load(Ordering::Relaxed),
                outcome != MOCK_START_FAILURE,
                "the wipe must happen after, not before, pam_end"
            );
            assert!(
                PASSWORD_OBSERVED_READY.load(Ordering::Acquire),
                "PasswordC was not deallocated on outcome {outcome}"
            );
            assert_eq!(
                observed_password_bytes(),
                [0; PASSWORD_LEN],
                "plaintext survived PasswordC on outcome {outcome}"
            );
        }
    }

    #[test]
    fn password_c_nul_error_does_not_retain_plaintext() {
        let Err(bytes) = PasswordC::new("hunter\0two") else {
            panic!("an interior NUL must be refused");
        };
        assert_eq!(bytes, [0; 10]);
    }

    /// Interior NULs cannot be represented by PAM's C API and never reach it.
    #[test]
    fn a_password_with_an_interior_nul_is_refused_before_pam() {
        PAM_START_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        let library = library_that_counts_start_calls();
        let password = Secret("hunter\0two".to_owned());
        assert_eq!(
            authenticate(&library, "login", "user", &password),
            Err("that is not a password this machine could have".to_owned())
        );
        assert_eq!(PAM_START_CALLS.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// PAM_DISALLOW_NULL_AUTHTOK is a flag modules may honor, not an
    /// application-side check. The lock screen itself must refuse empty input.
    #[test]
    fn an_empty_password_is_refused_before_pam() {
        PAM_START_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        let library = library_that_counts_start_calls();
        let password = Secret(String::new());
        assert_eq!(
            authenticate(&library, "login", "user", &password),
            Err("an empty password cannot unlock this session".to_owned())
        );
        assert_eq!(PAM_START_CALLS.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn dlerror_string_handles_null_and_messages() {
        // SAFETY: null is explicitly handled; the C literal is NUL-terminated.
        unsafe {
            assert_eq!(dlerror_string(std::ptr::null()), "unknown error");
            assert_eq!(dlerror_string(c"libpam missing".as_ptr()), "libpam missing");
        }
    }

    #[test]
    fn zero_cstr_and_free_responses_wipe_prior_buffers() {
        // SAFETY: every allocation comes from libc calloc/strdup and is freed
        // once, matching `converse`'s cleanup contract.
        unsafe {
            let secret = libc::strdup(c"hunter2".as_ptr());
            assert!(!secret.is_null());
            zero_cstr(secret);
            assert_eq!(std::slice::from_raw_parts(secret.cast::<u8>(), 7), [0; 7]);
            libc::free(secret.cast());

            let array = libc::calloc(3, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
            assert!(!array.is_null());
            (*array.offset(0)).resp = libc::strdup(c"first".as_ptr());
            (*array.offset(1)).resp = std::ptr::null_mut();
            (*array.offset(2)).resp = libc::strdup(c"third".as_ptr());
            assert!(!(*array.offset(0)).resp.is_null());
            assert!(!(*array.offset(2)).resp.is_null());
            free_responses(array, 3);
        }
    }
}
