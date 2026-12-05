//! Calls into the Java half of the Android app, `CampfireActivity`.
//!
//! The Java side never calls back into Rust: results such as a picked photo
//! or an invite link are collected by polling. This module builds on every
//! platform so desktop builds check it, but only Android starts it.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use jni::objects::{GlobalRef, JByteArray, JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

struct Bridge {
    vm: JavaVM,
    activity: GlobalRef,
}

/// The current activity. Android may destroy the activity and make a new
/// one in the same process, which starts the app again: each start replaces
/// the bridge, so calls never go to an activity that's gone.
static BRIDGE: Mutex<Option<Arc<Bridge>>> = Mutex::new(None);

/// Remember the Java VM and the activity. Call at each start with the
/// pointers android-activity hands out.
pub fn init(vm: *mut c_void, activity: *mut c_void) {
    // SAFETY: android-activity guarantees both pointers are valid for the
    // life of the process (the VM) and of the activity (a global reference).
    let Ok(vm) = (unsafe { JavaVM::from_raw(vm.cast()) }) else {
        return;
    };
    let activity = {
        let Ok(env) = vm.attach_current_thread() else {
            return;
        };
        // SAFETY: as above; we take our own global reference right away.
        let object = unsafe { JObject::from_raw(activity.cast()) };
        let Ok(global) = env.new_global_ref(object) else {
            return;
        };
        global
    };
    *BRIDGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Bridge { vm, activity }));
}

/// Run `f` against the activity on the current thread, attaching it to the
/// VM if needed. A Java exception becomes `None`.
fn call<T>(f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> jni::errors::Result<T>) -> Option<T> {
    let bridge = BRIDGE.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    let mut env = bridge.vm.attach_current_thread().ok()?;
    let result = f(&mut env, bridge.activity.as_obj());
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        return None;
    }
    result.ok()
}

fn string(env: &mut JNIEnv<'_>, object: JObject<'_>) -> jni::errors::Result<Option<String>> {
    if object.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(&JString::from(object))?.into()))
}

/// Whether the activity is in front with the focus. Unknown counts as yes.
pub fn is_active() -> bool {
    call(|env, activity| env.call_method(activity, "isActive", "()Z", &[])?.z()).unwrap_or(true)
}

pub fn take_link() -> Option<String> {
    call(|env, activity| {
        let link = env
            .call_method(activity, "takeLink", "()Ljava/lang/String;", &[])?
            .l()?;
        string(env, link)
    })
    .flatten()
}

pub fn copy_text(text: &str) -> bool {
    call(|env, activity| {
        let text = env.new_string(text)?;
        env.call_method(
            activity,
            "copyText",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&text)],
        )?;
        Ok(())
    })
    .is_some()
}

pub fn paste_text() -> Option<String> {
    call(|env, activity| {
        let text = env
            .call_method(activity, "pasteText", "()Ljava/lang/String;", &[])?
            .l()?;
        string(env, text)
    })
    .flatten()
}

pub fn open_link(url: &str) {
    call(|env, activity| {
        let url = env.new_string(url)?;
        env.call_method(
            activity,
            "openLink",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&url)],
        )?;
        Ok(())
    });
}

pub fn ask_for_notifications() {
    call(|env, activity| {
        env.call_method(activity, "askForNotifications", "()V", &[])?;
        Ok(())
    });
}

pub fn ask_for_microphone() {
    call(|env, activity| {
        env.call_method(activity, "askForMicrophone", "()V", &[])?;
        Ok(())
    });
}

/// Start or stop the foreground service that keeps a call going while the
/// app is in the background. Returns whether it runs now.
pub fn call_service(on: bool) -> bool {
    if !on {
        call(|env, activity| {
            env.call_method(activity, "stopCallService", "()V", &[])?;
            Ok(())
        });
        return false;
    }
    call(|env, activity| {
        env.call_method(activity, "startCallService", "()Z", &[])?
            .z()
    })
    .unwrap_or(false)
}

/// Whether Back was pressed since the last time this was asked. Asking
/// often also tells the activity the app is there to handle Back.
pub fn take_back() -> bool {
    call(|env, activity| env.call_method(activity, "takeBack", "()Z", &[])?.z()).unwrap_or(false)
}

/// The app is stopping: let Back close the activity as usual again.
pub fn stop_handling_back() {
    call(|env, activity| {
        env.call_method(activity, "stopHandlingBack", "()V", &[])?;
        Ok(())
    });
}

/// Go to the background without closing, like the Home button.
pub fn move_to_back() {
    call(|env, activity| {
        env.call_method(activity, "moveToBack", "()V", &[])?;
        Ok(())
    });
}

/// Whether the question [`ask_for_microphone`] put up has been answered
/// (or none was needed).
pub fn microphone_answered() -> bool {
    call(|env, activity| {
        env.call_method(activity, "microphoneAnswered", "()Z", &[])?
            .z()
    })
    .unwrap_or(true)
}

pub fn notify(title: &str, text: &str) {
    call(|env, activity| {
        let title = env.new_string(title)?;
        let text = env.new_string(text)?;
        env.call_method(
            activity,
            "notify",
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(&title), JValue::Object(&text)],
        )?;
        Ok(())
    });
}

pub fn pick_image(only_gifs: bool) -> bool {
    call(|env, activity| {
        env.call_method(
            activity,
            "pickImage",
            "(Z)V",
            &[JValue::Bool(u8::from(only_gifs))],
        )?;
        Ok(())
    })
    .is_some()
}

pub fn pick_finished() -> bool {
    call(|env, activity| env.call_method(activity, "pickFinished", "()Z", &[])?.z()).unwrap_or(true)
}

/// The picked photo's name and bytes, once the picker has finished.
pub fn take_picked() -> Option<(String, Vec<u8>)> {
    call(|env, activity| {
        let bytes = env
            .call_method(activity, "takePickedBytes", "()[B", &[])?
            .l()?;
        if bytes.is_null() {
            return Ok(None);
        }
        let bytes = env.convert_byte_array(JByteArray::from(bytes))?;
        let name = env
            .call_method(activity, "takePickedName", "()Ljava/lang/String;", &[])?
            .l()?;
        let name = string(env, name)?.unwrap_or_else(|| "image".into());
        Ok(Some((name, bytes)))
    })
    .flatten()
}

/// Save into Downloads/Campfire; returns where the file went.
pub fn save_to_downloads(name: &str, mime: &str, bytes: &[u8]) -> Option<String> {
    call(|env, activity| {
        let name = env.new_string(name)?;
        let mime = env.new_string(mime)?;
        let bytes = env.byte_array_from_slice(bytes)?;
        let saved = env
            .call_method(
                activity,
                "saveToDownloads",
                "(Ljava/lang/String;Ljava/lang/String;[B)Ljava/lang/String;",
                &[
                    JValue::Object(&name),
                    JValue::Object(&mime),
                    JValue::Object(&bytes),
                ],
            )?
            .l()?;
        string(env, saved)
    })
    .flatten()
}
