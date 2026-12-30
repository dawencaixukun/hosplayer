//! Windows 全局热键（WH_KEYBOARD_LL 钩子，独立消息泵线程，按住不连发）。
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Combo {
    pub vk: u32,
    pub mods: BTreeSet<&'static str>,
}

fn key_vk(name: &str) -> Option<u32> {
    let k = name.trim().to_lowercase();
    let v = match k.as_str() {
        "space" => 0x20,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "enter" | "return" => 0x0D,
        "backspace" => 0x08,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "minus" | "-" => 0xBD,
        "=" | "equals" => 0xBB,
        "," => 0xBC,
        "." => 0xBE,
        "/" => 0xBF,
        ";" => 0xBA,
        "'" => 0xDE,
        "[" | "bracketleft" => 0xDB,
        "]" | "bracketright" => 0xDD,
        "\\" | "backslash" => 0xDC,
        "`" | "grave" => 0xC0,
        s if s.starts_with('f') && s[1..].parse::<u32>().map(|n| (1..=12).contains(&n)).unwrap_or(false) => {
            0x6F + s[1..].parse::<u32>().unwrap()
        }
        s if s.starts_with("num") && s[3..].parse::<u32>().map(|n| n <= 9).unwrap_or(false) => {
            0x60 + s[3..].parse::<u32>().unwrap()
        }
        s if s.len() == 1 => {
            let ch = s.chars().next().unwrap();
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase() as u32
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(v)
}

pub fn parse_combo(combo: &str) -> anyhow::Result<Combo> {
    let parts: Vec<String> = combo
        .split('+')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        anyhow::bail!("无效热键: {combo}");
    }
    let mut mods: BTreeSet<&'static str> = BTreeSet::new();
    for p in &parts[..parts.len() - 1] {
        match p.as_str() {
            "ctrl" | "control" => {
                mods.insert("ctrl");
            }
            "alt" => {
                mods.insert("alt");
            }
            "shift" => {
                mods.insert("shift");
            }
            "win" => {
                mods.insert("win");
            }
            _ => anyhow::bail!("未知修饰键: {p}（热键 {combo}）"),
        }
    }
    let vk = key_vk(parts.last().unwrap())
        .ok_or_else(|| anyhow::anyhow!("未知按键: {}（热键 {combo}）", parts.last().unwrap()))?;
    Ok(Combo { vk, mods })
}

pub fn validate_bindings(bindings: &BTreeMap<String, String>) -> anyhow::Result<()> {
    let mut seen: HashMap<Combo, String> = HashMap::new();
    for (action, combo) in bindings {
        let parsed = parse_combo(combo)?;
        if let Some(prev) = seen.insert(parsed, action.clone()) {
            anyhow::bail!("热键 {combo} 重复绑定到「{prev}」和「{action}」");
        }
    }
    Ok(())
}

fn is_mod_vk(vk: u32) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5)
}

fn mods_from_down(down: &BTreeSet<u32>) -> BTreeSet<&'static str> {
    let mut m = BTreeSet::new();
    if down.contains(&0x11) || down.contains(&0xA2) || down.contains(&0xA3) {
        m.insert("ctrl");
    }
    if down.contains(&0x12) || down.contains(&0xA4) || down.contains(&0xA5) {
        m.insert("alt");
    }
    if down.contains(&0x10) || down.contains(&0xA0) || down.contains(&0xA1) {
        m.insert("shift");
    }
    if down.contains(&0x5B) || down.contains(&0x5C) {
        m.insert("win");
    }
    m
}

struct HookContext {
    bindings: HashMap<Combo, String>,
    callback: Arc<dyn Fn(String) + Send + Sync>,
    down: BTreeSet<u32>,
    swallowed: BTreeSet<u32>,
    paused: bool,
}

static GLOBAL_HOOK_CTX: Mutex<Option<HookContext>> = Mutex::new(None);

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == 0 {
        let kb = *(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode;
        let wp = wparam.0 as u32;
        let mut fired: Option<(Arc<dyn Fn(String) + Send + Sync>, String)> = None;
        let mut swallow = false;

        if let Some(mut guard) = GLOBAL_HOOK_CTX.try_lock() {
            if let Some(ctx) = guard.as_mut() {
                if wp == WM_KEYDOWN || wp == WM_SYSKEYDOWN {
                    if ctx.down.contains(&vk) {
                        if ctx.swallowed.contains(&vk) {
                            return LRESULT(1);
                        }
                    } else {
                        ctx.down.insert(vk);
                        if !ctx.paused && !is_mod_vk(vk) {
                            let combo = Combo {
                                vk,
                                mods: mods_from_down(&ctx.down),
                            };
                            if let Some(action) = ctx.bindings.get(&combo) {
                                ctx.swallowed.insert(vk);
                                swallow = true;
                                fired = Some((ctx.callback.clone(), action.clone()));
                            }
                        }
                    }
                } else if wp == WM_KEYUP || wp == WM_SYSKEYUP {
                    ctx.down.remove(&vk);
                    if ctx.swallowed.remove(&vk) {
                        return LRESULT(1);
                    }
                }
            }
        }

        if let Some((cb, act)) = fired {
            cb(act);
        }
        if swallow {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub struct HotkeyManager {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl HotkeyManager {
    pub fn start(
        bindings: &BTreeMap<String, String>,
        callback: Arc<dyn Fn(String) + Send + Sync>,
    ) -> anyhow::Result<Self> {
        validate_bindings(bindings)?;
        let mut map = HashMap::new();
        for (a, c) in bindings {
            map.insert(parse_combo(c)?, a.clone());
        }
        *GLOBAL_HOOK_CTX.lock() = Some(HookContext {
            bindings: map,
            callback,
            down: BTreeSet::new(),
            swallowed: BTreeSet::new(),
            paused: false,
        });

        let (tx, rx) = mpsc::channel::<Result<u32, String>>();
        let join = thread::Builder::new()
            .name("vp-hotkeys".into())
            .spawn(move || unsafe {
                let tid = GetCurrentThreadId();
                let hmod = GetModuleHandleW(None).unwrap_or_default();
                match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hmod, 0) {
                    Ok(hook) => {
                        let _ = tx.send(Ok(tid));
                        let mut msg = MSG::default();
                        loop {
                            let r = GetMessageW(&mut msg, None, 0, 0).0;
                            if r == 0 || r == -1 {
                                break;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let _ = UnhookWindowsHookEx(hook);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("SetWindowsHookExW 失败: {e}")));
                    }
                }
            })?;

        match rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(tid)) => Ok(Self {
                thread_id: tid,
                join: Some(join),
            }),
            Ok(Err(e)) => anyhow::bail!(e),
            Err(_) => anyhow::bail!("全局热键线程启动超时"),
        }
    }

    pub fn set_paused(paused: bool) {
        if let Some(ctx) = GLOBAL_HOOK_CTX.lock().as_mut() {
            ctx.paused = paused;
            if paused {
                ctx.swallowed.clear();
            }
        }
    }

    pub fn update_bindings(bindings: &BTreeMap<String, String>) -> anyhow::Result<()> {
        validate_bindings(bindings)?;
        let mut map = HashMap::new();
        for (a, c) in bindings {
            map.insert(parse_combo(c)?, a.clone());
        }
        if let Some(ctx) = GLOBAL_HOOK_CTX.lock().as_mut() {
            ctx.bindings = map;
            ctx.swallowed.clear();
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            self.thread_id = 0;
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        *GLOBAL_HOOK_CTX.lock() = None;
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.stop();
    }
}
