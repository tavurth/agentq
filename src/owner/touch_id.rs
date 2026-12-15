//! macOS: LocalAuthentication's device-owner policy, so the system's own
//! dialog asks for Touch ID, or the login password where there is no
//! sensor or the owner chooses it. The reason line names the request.
//! Works from a command-line process; the reply comes on a private queue,
//! so the caller only waits for it.

use std::ffi::CString;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};

use super::approver::{Approver, Verdict};
use super::prompt::Prompt;

#[link(name = "LocalAuthentication", kind = "framework")]
extern "C" {}

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

/// `LAPolicyDeviceOwnerAuthentication`: biometrics, else the password.
const DEVICE_OWNER: isize = 2;

pub struct TouchId;

fn context() -> Option<Retained<AnyObject>> {
    let cls = AnyClass::get(c"LAContext")?;
    // SAFETY: `+new` on LAContext returns a retained instance or nil.
    unsafe { msg_send![cls, new] }
}

fn ns_string(text: &str) -> Option<Retained<AnyObject>> {
    let cls = AnyClass::get(c"NSString")?;
    let c = CString::new(text.replace('\0', " ")).ok()?;
    // SAFETY: a NUL-terminated UTF-8 string; the result is retained by objc2.
    unsafe { msg_send![cls, stringWithUTF8String: c.as_ptr()] }
}

fn can_evaluate(ctx: &AnyObject) -> bool {
    let none: *mut *mut AnyObject = std::ptr::null_mut();
    // SAFETY: a valid policy constant and a null error out-pointer, which the API allows.
    let ok: Bool = unsafe { msg_send![ctx, canEvaluatePolicy: DEVICE_OWNER, error: none] };
    ok.as_bool()
}

impl Approver for TouchId {
    fn name(&self) -> &str {
        "Touch ID or password (macOS)"
    }

    fn presence(&self) -> bool {
        true
    }

    fn available(&self) -> bool {
        context().is_some_and(|c| can_evaluate(&c))
    }

    fn approve(&self, prompt: &Prompt, timeout: Duration) -> Verdict {
        let Some(ctx) = context() else {
            return Verdict::Unavailable("LocalAuthentication is not available".into());
        };
        if !can_evaluate(&ctx) {
            return Verdict::Unavailable(
                "this session cannot ask for the owner (no Touch ID or password dialog)".into(),
            );
        }
        let Some(reason) = ns_string(&prompt.reason()) else {
            return Verdict::Unavailable("the reason did not convert".into());
        };
        let (tx, rx) = mpsc::channel::<bool>();
        let reply = RcBlock::new(move |ok: Bool, _error: *mut AnyObject| {
            let _ = tx.send(ok.as_bool());
        });
        // SAFETY: the context, an NSString and a block of the signature the
        // API documents, `void (^)(BOOL success, NSError *error)`.
        let () = unsafe { msg_send![&*ctx, evaluatePolicy: DEVICE_OWNER, localizedReason: &*reason, reply: &*reply] };
        match rx.recv_timeout(timeout) {
            Ok(true) => Verdict::Approved,
            Ok(false) => Verdict::Refused("the owner did not authenticate (cancelled or failed)".into()),
            Err(_) => {
                // SAFETY: ends the pending evaluation; the reply then runs and is ignored.
                let () = unsafe { msg_send![&*ctx, invalidate] };
                Verdict::TimedOut
            }
        }
    }
}
