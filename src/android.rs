//! Android glue, called from Rust only. Everything Android-specific that
//! needs the framework (runtime permissions, foreground service) goes
//! through JNI from here; the single Java class in the APK is
//! `PlaybackService`, which forwards notification / media-session events
//! back into Rust through `nativeAction`.

use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jobject, JavaVM as RawJavaVM};
use jni::{JNIEnv, JavaVM};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct AndroidContext {
    vm: usize,
    activity: usize,
}

static CONTEXT: Mutex<Option<AndroidContext>> = Mutex::new(None);
/// Direct action handler, invoked on the Java thread that delivered
/// the notification/media-session action. It must work with no
/// activity and no UI alive, so it goes straight to the global app
/// state instead of queueing for a UI tick that may never run.
static ACTION_HANDLER: Mutex<Option<Arc<dyn Fn(String) + Send + Sync>>> = Mutex::new(None);
/// Cached global refs. The service class must be loaded through the
/// app classloader: FindClass from a native thread uses the system
/// classloader, which cannot see id.efzyn.rustune.PlaybackService and
/// fails (previously silently, so no notification ever appeared).
static SERVICE_CLASS: Mutex<Option<GlobalRef>> = Mutex::new(None);
/// Application context survives activity destruction; the activity
/// pointer does not. Service intents go through this.
static APP_CONTEXT: Mutex<Option<GlobalRef>> = Mutex::new(None);
static NOTIFICATION_PERMISSION_ASKED: AtomicBool = AtomicBool::new(false);

pub fn init(vm_ptr: *mut std::ffi::c_void, activity_ptr: *mut std::ffi::c_void) {
    // NOTE: do not call ndk_context::initialize_android_context here.
    // android-activity already initialized it before android_main, and
    // that function asserts on a second call, which panicked instantly
    // on every launch (activity finished, process stayed cached).
    // cpal finds the JavaVM/activity through that existing context.
    // Replace on every launch: a recreated activity has a new pointer.
    *CONTEXT.lock().unwrap() = Some(AndroidContext {
        vm: vm_ptr as usize,
        activity: activity_ptr as usize,
    });
}

pub fn register_action_handler(handler: Arc<dyn Fn(String) + Send + Sync>) {
    *ACTION_HANDLER.lock().unwrap() = Some(handler);
}

fn with_env<R>(f: impl FnOnce(&mut JNIEnv, &JObject) -> Result<R, String>) -> Result<R, String> {
    let context = {
        let guard = CONTEXT.lock().unwrap();
        let context = guard.as_ref().ok_or("Android context is not ready")?;
        AndroidContext {
            vm: context.vm,
            activity: context.activity,
        }
    };
    let vm = unsafe { JavaVM::from_raw(context.vm as *mut RawJavaVM) }
        .map_err(|e| e.to_string())?;
    // The activity pointer is a global reference owned by android-activity.
    // ManuallyDrop prevents jni from calling DeleteLocalRef on it.
    let activity =
        std::mem::ManuallyDrop::new(unsafe { JObject::from_raw(context.activity as jobject) });
    // The NativeActivity main thread is already attached by the framework.
    // attach_current_thread() + dropping its guard would detach that thread,
    // after which the framework's own JNI calls crash the process. Only
    // attach (and detach on drop) when the thread is not attached yet,
    // which is the case for our worker threads.
    let result = match vm.get_env() {
        Ok(mut env) => {
            let result = f(&mut env, &activity);
            clear_exception(&mut env);
            result
        }
        Err(_) => {
            let mut guard = vm.attach_current_thread().map_err(|e| e.to_string())?;
            let result = f(&mut guard, &activity);
            clear_exception(&mut guard);
            result
        }
    };
    result
}

fn clear_exception(env: &mut JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        // Goes to logcat; invaluable when a device reports a force close.
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

fn sdk_int(env: &mut JNIEnv) -> i32 {
    let Ok(build) = env.find_class("android/os/Build$VERSION") else {
        return 26;
    };
    env.get_static_field(build, "SDK_INT", "I")
        .and_then(|value| value.i())
        .unwrap_or(26)
}

/// Ask for the runtime permissions the MVP needs. The result is not
/// delivered back to NativeActivity, so the library scan simply re-runs
/// when the user taps rescan after granting.
pub fn request_permissions() {
    let result = with_env(|env, activity| {
        let sdk = sdk_int(env);
        let mut permissions: Vec<&str> = Vec::new();
        if sdk >= 33 {
            permissions.push("android.permission.READ_MEDIA_AUDIO");
            permissions.push("android.permission.POST_NOTIFICATIONS");
        } else {
            permissions.push("android.permission.READ_EXTERNAL_STORAGE");
        }
        let string_class = env
            .find_class("java/lang/String")
            .map_err(|e| e.to_string())?;
        let array = env
            .new_object_array(permissions.len() as i32, &string_class, JObject::null())
            .map_err(|e| e.to_string())?;
        for (index, permission) in permissions.iter().enumerate() {
            let value = env.new_string(permission).map_err(|e| e.to_string())?;
            env.set_object_array_element(&array, index as i32, &value)
                .map_err(|e| e.to_string())?;
        }
        env.call_method(
            activity,
            "requestPermissions",
            "([Ljava/lang/String;I)V",
            &[JValue::Object(&array.into()), JValue::Int(1001)],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    });
    if let Err(message) = result {
        eprintln!("rustune: request_permissions failed: {message}");
    }
}

/// Load PlaybackService through the app classloader and cache a global
/// reference. FindClass from native threads uses the system
/// classloader and cannot find app classes.
fn service_class(env: &mut JNIEnv, context: &JObject) -> Result<GlobalRef, String> {
    if let Some(cached) = SERVICE_CLASS.lock().unwrap().as_ref() {
        return env
            .new_global_ref(cached.as_obj())
            .map_err(|e| format!("new_global_ref(service class): {e}"));
    }
    let class_loader = env
        .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .and_then(|value| value.l())
        .map_err(|e| format!("getClassLoader: {e}"))?;
    let class_name = env
        .new_string("id.efzyn.rustune.PlaybackService")
        .map_err(|e| e.to_string())?;
    let class = env
        .call_method(
            &class_loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&class_name.into())],
        )
        .and_then(|value| value.l())
        .map_err(|e| format!("loadClass(PlaybackService): {e}"))?;
    let global = env
        .new_global_ref(&class)
        .map_err(|e| format!("new_global_ref(service class): {e}"))?;
    let cached = env
        .new_global_ref(global.as_obj())
        .map_err(|e| format!("new_global_ref(service class): {e}"))?;
    *SERVICE_CLASS.lock().unwrap() = Some(cached);
    eprintln!("rustune: PlaybackService class loaded via app classloader");
    Ok(global)
}

/// Application context, cached as a global ref. Falls back to the
/// activity itself if getApplicationContext somehow fails.
fn app_context(env: &mut JNIEnv, activity: &JObject) -> Result<GlobalRef, String> {
    if let Some(cached) = APP_CONTEXT.lock().unwrap().as_ref() {
        return env
            .new_global_ref(cached.as_obj())
            .map_err(|e| format!("new_global_ref(app context): {e}"));
    }
    let context = env
        .call_method(activity, "getApplicationContext", "()Landroid/content/Context;", &[])
        .and_then(|value| value.l())
        .map_err(|e| format!("getApplicationContext: {e}"))?;
    let global = env
        .new_global_ref(&context)
        .map_err(|e| format!("new_global_ref(app context): {e}"))?;
    let cached = env
        .new_global_ref(global.as_obj())
        .map_err(|e| format!("new_global_ref(app context): {e}"))?;
    *APP_CONTEXT.lock().unwrap() = Some(cached);
    Ok(global)
}

/// On Android 13+ the media notification (and with it the quick
/// settings media controls) needs POST_NOTIFICATIONS. Ask once from
/// the activity before the first playback starts the service.
fn ensure_notification_permission(env: &mut JNIEnv, activity: &JObject) {
    if sdk_int(env) < 33 || NOTIFICATION_PERMISSION_ASKED.swap(true, Ordering::Relaxed) {
        return;
    }
    let permission = match env.new_string("android.permission.POST_NOTIFICATIONS") {
        Ok(permission) => permission,
        Err(error) => {
            eprintln!("rustune: notification permission check failed: {error}");
            return;
        }
    };
    let granted = env
        .call_method(
            activity,
            "checkSelfPermission",
            "(Ljava/lang/String;)I",
            &[JValue::Object(&permission.into())],
        )
        .and_then(|value| value.i())
        .unwrap_or(-1);
    if granted == 0 {
        return; // PERMISSION_GRANTED
    }
    eprintln!("rustune: POST_NOTIFICATIONS not granted, requesting");
    let string_class = match env.find_class("java/lang/String") {
        Ok(class) => class,
        Err(error) => {
            eprintln!("rustune: notification permission request failed: {error}");
            return;
        }
    };
    let array = match env.new_object_array(1, &string_class, JObject::null()) {
        Ok(array) => array,
        Err(error) => {
            eprintln!("rustune: notification permission request failed: {error}");
            return;
        }
    };
    let permission = match env.new_string("android.permission.POST_NOTIFICATIONS") {
        Ok(permission) => permission,
        Err(error) => {
            eprintln!("rustune: notification permission request failed: {error}");
            return;
        }
    };
    if let Err(error) = env.set_object_array_element(&array, 0, &permission) {
        eprintln!("rustune: notification permission request failed: {error}");
        return;
    }
    if let Err(error) = env.call_method(
        activity,
        "requestPermissions",
        "([Ljava/lang/String;I)V",
        &[JValue::Object(&array.into()), JValue::Int(1002)],
    ) {
        eprintln!("rustune: notification permission request failed: {error}");
    }
}

/// Start or update the foreground playback service + notification.
/// The media notification and the Android quick-settings media
/// controls both come from this service's MediaSession, so every
/// failure here is logged instead of swallowed.
pub fn update_playback_service(
    title: &str,
    artist: &str,
    album: &str,
    playing: bool,
    position_secs: f64,
    duration_secs: f64,
) {
    let result = with_env(|env, activity| {
        ensure_notification_permission(env, activity);
        let context = app_context(env, activity)?;
        let service_class = service_class(env, context.as_obj())?;
        let intent_class = env
            .find_class("android/content/Intent")
            .map_err(|e| format!("find_class(Intent): {e}"))?;
        let intent = env
            .new_object(
                &intent_class,
                "(Landroid/content/Context;Ljava/lang/Class;)V",
                &[
                    JValue::Object(context.as_obj()),
                    JValue::Object(service_class.as_obj()),
                ],
            )
            .map_err(|e| format!("new Intent: {e}"))?;
        let action = env
            .new_string("id.efzyn.rustune.UPDATE")
            .map_err(|e| e.to_string())?;
        env.call_method(
            &intent,
            "setAction",
            "(Ljava/lang/String;)Landroid/content/Intent;",
            &[JValue::Object(&action.into())],
        )
        .map_err(|e| format!("Intent.setAction: {e}"))?;
        for (key, value) in [("title", title), ("artist", artist), ("album", album)] {
            let key = env.new_string(key).map_err(|e| e.to_string())?;
            let value = env.new_string(value).map_err(|e| e.to_string())?;
            env.call_method(
                &intent,
                "putExtra",
                "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;",
                &[JValue::Object(&key.into()), JValue::Object(&value.into())],
            )
            .map_err(|e| format!("Intent.putExtra(string): {e}"))?;
        }
        let playing_key = env.new_string("playing").map_err(|e| e.to_string())?;
        env.call_method(
            &intent,
            "putExtra",
            "(Ljava/lang/String;Z)Landroid/content/Intent;",
            &[JValue::Object(&playing_key.into()), JValue::Bool(playing as u8)],
        )
        .map_err(|e| format!("Intent.putExtra(playing): {e}"))?;
        for (key, value) in [
            ("position_ms", (position_secs.max(0.0) * 1000.0) as i64),
            ("duration_ms", (duration_secs.max(0.0) * 1000.0) as i64),
        ] {
            let key = env.new_string(key).map_err(|e| e.to_string())?;
            env.call_method(
                &intent,
                "putExtra",
                "(Ljava/lang/String;J)Landroid/content/Intent;",
                &[JValue::Object(&key.into()), JValue::Long(value)],
            )
            .map_err(|e| format!("Intent.putExtra(long): {e}"))?;
        }

        let method = if sdk_int(env) >= 26 {
            "startForegroundService"
        } else {
            "startService"
        };
        env.call_method(
            context.as_obj(),
            method,
            "(Landroid/content/Intent;)Landroid/content/ComponentName;",
            &[JValue::Object(&intent)],
        )
        .map_err(|e| format!("{method}: {e}"))?;
        Ok(())
    });
    if let Err(message) = result {
        eprintln!("rustune: update_playback_service failed: {message}");
    }
}

pub fn stop_playback_service() {
    let result = with_env(|env, activity| {
        let context = app_context(env, activity)?;
        let service_class = service_class(env, context.as_obj())?;
        let intent_class = env
            .find_class("android/content/Intent")
            .map_err(|e| format!("find_class(Intent): {e}"))?;
        let intent = env
            .new_object(
                &intent_class,
                "(Landroid/content/Context;Ljava/lang/Class;)V",
                &[
                    JValue::Object(context.as_obj()),
                    JValue::Object(service_class.as_obj()),
                ],
            )
            .map_err(|e| format!("new Intent: {e}"))?;
        env.call_method(
            context.as_obj(),
            "stopService",
            "(Landroid/content/Intent;)Z",
            &[JValue::Object(&intent)],
        )
        .map_err(|e| format!("stopService: {e}"))?;
        Ok(())
    });
    if let Err(message) = result {
        eprintln!("rustune: stop_playback_service failed: {message}");
    }
}

/// Called by PlaybackService (notification buttons, media session,
/// audio-focus loss, headset unplug). Actions: play, pause, toggle,
/// next, previous, stop. Handled directly against the global app
/// state so it works while the activity/UI is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_id_efzyn_rustune_PlaybackService_nativeAction(
    mut env: JNIEnv,
    _class: JClass,
    action: JString,
) {
    let action: String = env
        .get_string(&action)
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    eprintln!("rustune: nativeAction {action}");
    let handler = ACTION_HANDLER.lock().ok().and_then(|guard| guard.clone());
    match handler {
        Some(handler) => handler(action),
        None => eprintln!("rustune: nativeAction {action} dropped, no handler registered"),
    }
}
