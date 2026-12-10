use collections::HashMap;
use gpui::{App, Global, Keystroke, Window, WindowId};

/// The system shortcuts each window wants to reserve while it is the active window.
#[derive(Default)]
struct SystemHotkeyRequests {
    by_window: HashMap<WindowId, Vec<Keystroke>>,
}

impl Global for SystemHotkeyRequests {}

pub(crate) fn init(cx: &mut App) {
    cx.set_global(SystemHotkeyRequests::default());
    cx.on_window_closed(|cx, window_id| {
        cx.default_global::<SystemHotkeyRequests>()
            .by_window
            .remove(&window_id);
        #[cfg(target_os = "macos")]
        if !cx.is_test() {
            macos::set_window_hotkeys(window_id, None);
        }
    })
    .detach();

    #[cfg(target_os = "macos")]
    if !cx.is_test() {
        macos::restore_stale();
        cx.on_app_quit(|_| {
            macos::release();
            async {}
        })
        .detach();
    }
}

/// Reserves `keystrokes` from the operating system while `window` is active.
/// Currently supported on macOS for Command-digit system shortcuts.
pub(crate) fn set_window_system_hotkeys(window: &Window, keystrokes: Vec<Keystroke>, cx: &mut App) {
    let window_id = window.window_handle().window_id();
    let requests = &mut cx.default_global::<SystemHotkeyRequests>().by_window;
    if keystrokes.is_empty() {
        if requests.remove(&window_id).is_none() {
            return;
        }
    } else if requests.get(&window_id) == Some(&keystrokes) {
        return;
    } else {
        requests.insert(window_id, keystrokes);
    }
    window_activation_changed(window, cx);
}

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
pub(crate) fn window_activation_changed(window: &Window, cx: &mut App) {
    #[cfg(target_os = "macos")]
    if !cx.is_test() {
        let window_id = window.window_handle().window_id();
        let keystrokes = window.is_window_active().then(|| {
            cx.default_global::<SystemHotkeyRequests>()
                .by_window
                .get(&window_id)
                .cloned()
                .unwrap_or_default()
        });
        macos::set_window_hotkeys(window_id, keystrokes);
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn suppressed_system_hotkeys(window: &Window, cx: &App) -> Vec<Keystroke> {
    cx.try_global::<SystemHotkeyRequests>()
        .and_then(|requests| requests.by_window.get(&window.window_handle().window_id()))
        .cloned()
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
mod macos {
    use gpui::{Keystroke, WindowId};
    use parking_lot::Mutex;
    use std::{
        ffi::{c_char, c_int, c_void},
        fs,
        path::PathBuf,
        sync::OnceLock,
    };

    // WindowServer fires symbolic hotkeys even when the app handles their NSEvent.
    const MAX_SYMBOLIC_HOTKEY_ID: i32 = 512;
    // Kept from the GPUI implementation so restore files left by older builds are still found.
    const RESTORE_FILE_PREFIX: &str = "gpui-macos-symbolic-hotkeys-";

    const RTLD_LAZY: c_int = 1;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    type SetEnabledFn = unsafe extern "C" fn(i32, bool) -> i32;
    type GetValueFn = unsafe extern "C" fn(i32, *mut u16, *mut u16, *mut u32) -> i32;
    type IsEnabledFn = unsafe extern "C" fn(i32) -> bool;

    struct SkyLight {
        set_enabled: SetEnabledFn,
        is_enabled: IsEnabledFn,
        get_value: GetValueFn,
    }

    struct LockState {
        previously_enabled: Vec<i32>,
        window: Option<WindowId>,
        suppressed: Vec<Keystroke>,
    }

    static STATE: Mutex<LockState> = Mutex::new(LockState {
        previously_enabled: Vec::new(),
        window: None,
        suppressed: Vec::new(),
    });

    fn restore_path() -> PathBuf {
        std::env::temp_dir().join(format!("{RESTORE_FILE_PREFIX}{}", std::process::id()))
    }

    fn sky_light() -> Option<&'static SkyLight> {
        static SKY_LIGHT: OnceLock<Option<SkyLight>> = OnceLock::new();
        SKY_LIGHT
            .get_or_init(|| unsafe {
                let handle = dlopen(
                    c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight".as_ptr(),
                    RTLD_LAZY,
                );
                if handle.is_null() {
                    log::warn!(
                        "SkyLight.framework not available; macOS system hotkeys cannot be suppressed while focused"
                    );
                    return None;
                }
                let set_enabled = dlsym(handle, c"CGSSetSymbolicHotKeyEnabled".as_ptr());
                let is_enabled = dlsym(handle, c"CGSIsSymbolicHotKeyEnabled".as_ptr());
                let get_value = dlsym(handle, c"CGSGetSymbolicHotKeyValue".as_ptr());
                if set_enabled.is_null() || is_enabled.is_null() || get_value.is_null() {
                    log::warn!(
                        "CGS symbolic hotkey APIs missing; macOS system hotkeys cannot be suppressed while focused"
                    );
                    return None;
                }
                Some(SkyLight {
                    set_enabled: std::mem::transmute::<*mut c_void, SetEnabledFn>(set_enabled),
                    is_enabled: std::mem::transmute::<*mut c_void, IsEnabledFn>(is_enabled),
                    get_value: std::mem::transmute::<*mut c_void, GetValueFn>(get_value),
                })
            })
            .as_ref()
    }

    fn set_enabled(id: i32, enabled: bool) -> bool {
        let Some(sky_light) = sky_light() else {
            return false;
        };
        let error = unsafe { (sky_light.set_enabled)(id, enabled) };
        if error != 0 {
            log::error!("failed to set macOS hotkey {id} enabled={enabled}: {error}");
        }
        error == 0
    }

    fn is_enabled(id: i32) -> bool {
        let Some(sky_light) = sky_light() else {
            return false;
        };
        unsafe { (sky_light.is_enabled)(id) }
    }

    pub(super) const COMMAND: u32 = 1 << 20;
    pub(super) const SHIFT: u32 = 1 << 17;
    pub(super) const CONTROL: u32 = 1 << 18;
    pub(super) const OPTION: u32 = 1 << 19;
    pub(super) const FUNCTION: u32 = 1 << 23;

    /// Symbolic hotkeys store virtual key codes. Only the digit row matters here, and
    /// its key codes are the same physical keys on every layout.
    fn digit_for_key_code(key_code: u16) -> Option<&'static str> {
        Some(match key_code {
            0x1D => "0",
            0x12 => "1",
            0x13 => "2",
            0x14 => "3",
            0x15 => "4",
            0x17 => "5",
            0x16 => "6",
            0x1A => "7",
            0x1C => "8",
            0x19 => "9",
            _ => return None,
        })
    }

    pub(super) fn should_suppress(key: &str, modifiers: u32, suppressed: &[Keystroke]) -> bool {
        let modifiers = modifiers & (COMMAND | SHIFT | CONTROL | OPTION | FUNCTION);
        if key.len() != 1 || !key.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let shift = match modifiers {
            COMMAND => false,
            modifiers if modifiers == COMMAND | SHIFT => true,
            _ => return false,
        };
        suppressed.iter().any(|keystroke| {
            keystroke.key == key
                && keystroke.modifiers.platform
                && keystroke.modifiers.shift == shift
                && !keystroke.modifiers.control
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.function
        })
    }

    fn conflicting_ids(suppressed: &[Keystroke]) -> Vec<i32> {
        let Some(sky_light) = sky_light() else {
            return Vec::new();
        };
        if suppressed.is_empty() {
            return Vec::new();
        }
        (0..=MAX_SYMBOLIC_HOTKEY_ID)
            .filter(|id| {
                let mut equivalent = 0;
                let mut key_code = 0;
                let mut modifiers = 0;
                let error = unsafe {
                    (sky_light.get_value)(*id, &mut equivalent, &mut key_code, &mut modifiers)
                };
                if error != 0 || modifiers & COMMAND == 0 {
                    return false;
                }
                digit_for_key_code(key_code)
                    .is_some_and(|key| should_suppress(key, modifiers, suppressed))
            })
            .collect()
    }

    fn write_restore_file(ids: &[i32]) -> bool {
        let path = restore_path();
        let contents = ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let temporary_path = path.with_extension("tmp");
        if let Err(error) =
            fs::write(&temporary_path, contents).and_then(|()| fs::rename(&temporary_path, &path))
        {
            log::error!(
                "failed to persist macOS hotkey restore list to {}: {error}",
                path.display()
            );
            return false;
        }
        true
    }

    fn read_restore_file(path: &std::path::Path) -> Vec<i32> {
        match fs::read_to_string(path) {
            Ok(contents) => contents
                .split(',')
                .filter_map(|part| part.trim().parse::<i32>().ok())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                log::error!(
                    "failed to read macOS hotkey restore list from {}: {error}",
                    path.display()
                );
                Vec::new()
            }
        }
    }

    fn remove_restore_file(path: &std::path::Path) {
        if let Err(error) = fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::error!(
                "failed to remove macOS hotkey restore list {}: {error}",
                path.display()
            );
        }
    }

    fn pid_is_running(pid: u32) -> bool {
        unsafe extern "C" {
            fn kill(pid: i32, signal: c_int) -> c_int;
        }
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        unsafe { kill(pid, 0) == 0 }
    }

    fn enable_ids(ids: &[i32]) -> bool {
        let mut restored = true;
        for id in ids {
            restored &= set_enabled(*id, true);
        }
        restored
    }

    /// Re-enables hotkeys left disabled by a previous crash.
    pub(super) fn restore_stale() {
        let temp_dir = std::env::temp_dir();
        let entries = match fs::read_dir(&temp_dir) {
            Ok(entries) => entries,
            Err(error) => {
                log::error!(
                    "failed to scan {} for macOS hotkey restore files: {error}",
                    temp_dir.display()
                );
                return;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    log::error!("failed to read temp directory entry: {error}");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(pid) = name
                .strip_prefix(RESTORE_FILE_PREFIX)
                .and_then(|pid| pid.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == std::process::id() || pid_is_running(pid) {
                continue;
            }
            let path = entry.path();
            let ids = read_restore_file(&path);
            if enable_ids(&ids) {
                remove_restore_file(&path);
            }
        }
    }

    fn update_hotkeys(state: &mut LockState) {
        let desired = if state.window.is_some() {
            conflicting_ids(&state.suppressed)
        } else {
            Vec::new()
        };
        state
            .previously_enabled
            .retain(|id| desired.contains(id) || !set_enabled(*id, true));
        let newly_disabled: Vec<_> = desired
            .into_iter()
            .filter(|id| !state.previously_enabled.contains(id) && is_enabled(*id))
            .collect();
        let mut restore_ids = state.previously_enabled.clone();
        restore_ids.extend(&newly_disabled);
        if restore_ids.is_empty() {
            remove_restore_file(&restore_path());
            return;
        }
        // Persist before disabling so a crash cannot strand a system shortcut.
        if !write_restore_file(&restore_ids) {
            return;
        }
        for id in newly_disabled {
            if set_enabled(id, false) {
                state.previously_enabled.push(id);
            }
        }
    }

    /// `suppressed` is `Some` while `window` is the active window, and `None` once
    /// it stops being active. Deactivating the app also deactivates its key window.
    pub(super) fn set_window_hotkeys(window: WindowId, suppressed: Option<Vec<Keystroke>>) {
        let mut state = STATE.lock();
        if let Some(suppressed) = suppressed {
            if state.window == Some(window) && state.suppressed == suppressed {
                return;
            }
            state.window = Some(window);
            state.suppressed = suppressed;
        } else if state.window == Some(window) {
            state.window = None;
            state.suppressed.clear();
        } else {
            return;
        }
        update_hotkeys(&mut state);
    }

    pub(super) fn release() {
        let mut state = STATE.lock();
        state.window = None;
        state.suppressed.clear();
        update_hotkeys(&mut state);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::macos::{COMMAND, CONTROL, FUNCTION, OPTION, SHIFT, should_suppress};
    use gpui::{Keystroke, Modifiers};

    fn keystroke(key: &str, shift: bool) -> Keystroke {
        Keystroke {
            modifiers: Modifiers {
                platform: true,
                shift,
                ..Modifiers::none()
            },
            key: key.into(),
            key_char: None,
        }
    }

    #[test]
    fn suppress_only_requested_numbered_bookmark_shortcuts() {
        let suppressed = [keystroke("4", false), keystroke("3", true)];
        for number in 0..=9 {
            let key = number.to_string();
            assert!(!should_suppress(&key, COMMAND | SHIFT, &[]));
            assert!(!should_suppress(&key, COMMAND, &[]));
            assert_eq!(should_suppress(&key, COMMAND, &suppressed), number == 4);
            assert_eq!(
                should_suppress(&key, COMMAND | SHIFT, &suppressed),
                number == 3
            );
            for extra_modifier in [CONTROL, OPTION, FUNCTION] {
                assert!(!should_suppress(
                    &key,
                    COMMAND | extra_modifier,
                    &suppressed
                ));
                assert!(!should_suppress(
                    &key,
                    COMMAND | SHIFT | extra_modifier,
                    &suppressed
                ));
            }
            assert!(!should_suppress(&key, SHIFT, &suppressed));
            assert!(!should_suppress(&key, CONTROL, &suppressed));
        }
        for key in [" ", "space", "n", "q", "tab", "f4", "!"] {
            assert!(!should_suppress(key, COMMAND, &suppressed));
            assert!(!should_suppress(key, COMMAND | SHIFT, &suppressed));
        }
    }
}
