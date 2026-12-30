//! VB-Cable 端点发现、Windows 默认输入切换（COM IPolicyConfig）、端点格式检查/修复。
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs;
use std::path::Path;
use std::ptr;

use windows::core::{Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

const CABLE_MIC_KEYWORD: &str = "cable output";
const CABLE_SPK_KEYWORD: &str = "cable input";
const WAVE_FORMAT_PCM: u16 = 1;

// PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

// CPolicyConfig CLSID & IPolicyConfig IID
const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

#[repr(C)]
struct IPolicyConfigVtbl {
    // IUnknown
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // IPolicyConfig (12 methods)
    get_mix_format: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut WAVEFORMATEX) -> HRESULT,
    get_device_format: unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut *mut WAVEFORMATEX) -> HRESULT,
    reset_device_format: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    set_device_format: unsafe extern "system" fn(*mut c_void, PCWSTR, *const WAVEFORMATEX, *const WAVEFORMATEX) -> HRESULT,
    get_processing_period: unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut i64, *mut i64) -> HRESULT,
    set_processing_period: unsafe extern "system" fn(*mut c_void, PCWSTR, *const i64) -> HRESULT,
    get_share_mode: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut c_void) -> HRESULT,
    set_share_mode: unsafe extern "system" fn(*mut c_void, PCWSTR, *const c_void) -> HRESULT,
    get_property_value: unsafe extern "system" fn(*mut c_void, PCWSTR, *const c_void, *mut c_void) -> HRESULT,
    set_property_value: unsafe extern "system" fn(*mut c_void, PCWSTR, *const c_void, *const c_void) -> HRESULT,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, u32) -> HRESULT,
    set_endpoint_visibility: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

#[repr(C)]
struct RawPolicyConfig {
    vtbl: *const IPolicyConfigVtbl,
}

struct PolicyConfigHandle(*mut RawPolicyConfig);

impl PolicyConfigHandle {
    fn new() -> anyhow::Result<Self> {
        ensure_com();
        unsafe {
            let obj: *mut c_void = CoCreateInstance::<_, windows::core::IUnknown>(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL)
                .map(|u| {
                    let mut out: *mut c_void = ptr::null_mut();
                    let vtbl = *(u.as_raw() as *const *const IPolicyConfigVtbl);
                    let hr = ((*vtbl).query_interface)(u.as_raw(), &IID_IPOLICY_CONFIG, &mut out);
                    if hr.is_ok() {
                        out
                    } else {
                        ptr::null_mut()
                    }
                })
                .map_err(|e| anyhow::anyhow!("创建 PolicyConfig COM 失败: {e}"))?;
            if obj.is_null() {
                anyhow::bail!("查询 IPolicyConfig 接口失败");
            }
            Ok(Self(obj as *mut RawPolicyConfig))
        }
    }

    fn set_default_endpoint(&self, device_id: &str) -> anyhow::Result<()> {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let vtbl = &*(*self.0).vtbl;
            for role in [eConsole.0 as u32, eMultimedia.0 as u32, eCommunications.0 as u32] {
                let hr = (vtbl.set_default_endpoint)(self.0 as *mut c_void, PCWSTR(wide.as_ptr()), role);
                if hr.is_err() {
                    anyhow::bail!("SetDefaultEndpoint(role={role}) 失败: 0x{:08x}", hr.0 as u32);
                }
            }
        }
        Ok(())
    }

    fn get_device_format(&self, device_id: &str) -> anyhow::Result<FormatInfo> {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let vtbl = &*(*self.0).vtbl;
            let mut ptr_fmt: *mut WAVEFORMATEX = ptr::null_mut();
            let hr = (vtbl.get_device_format)(self.0 as *mut c_void, PCWSTR(wide.as_ptr()), 0, &mut ptr_fmt);
            if hr.is_err() || ptr_fmt.is_null() {
                anyhow::bail!("GetDeviceFormat 失败: 0x{:08x}", hr.0 as u32);
            }
            let fmt = *ptr_fmt;
            CoTaskMemFree(Some(ptr_fmt as *const c_void));
            Ok(FormatInfo {
                rate: fmt.nSamplesPerSec,
                bits: fmt.wBitsPerSample,
                channels: fmt.nChannels,
                tag: fmt.wFormatTag,
            })
        }
    }

    fn set_device_format(&self, device_id: &str, rate: u32, bits: u16, channels: u16) -> anyhow::Result<()> {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        let block = channels * (bits / 8);
        let wf = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: bits,
            cbSize: 0,
        };
        unsafe {
            let vtbl = &*(*self.0).vtbl;
            let hr = (vtbl.set_device_format)(
                self.0 as *mut c_void,
                PCWSTR(wide.as_ptr()),
                &wf as *const WAVEFORMATEX,
                &wf as *const WAVEFORMATEX,
            );
            if hr.is_err() {
                anyhow::bail!("SetDeviceFormat({rate}/{bits}/{channels}) 失败: 0x{:08x}", hr.0 as u32);
            }
        }
        Ok(())
    }
}

impl Drop for PolicyConfigHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let vtbl = &*(*self.0).vtbl;
                (vtbl.release)(self.0 as *mut c_void);
            }
            self.0 = ptr::null_mut();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
}

impl Endpoint {
    pub fn is_cable_mic(&self) -> bool {
        self.name.to_lowercase().contains(CABLE_MIC_KEYWORD)
    }

    pub fn is_cable_speaker(&self) -> bool {
        self.name.to_lowercase().contains(CABLE_SPK_KEYWORD)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatInfo {
    pub rate: u32,
    pub bits: u16,
    pub channels: u16,
    pub tag: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatCheckResult {
    pub ok: bool,
    pub changed: bool,
    pub message: Option<String>,
}

pub fn ensure_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn read_friendly_name(dev: &windows::Win32::Media::Audio::IMMDevice) -> String {
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
            return String::new();
        };
        let Ok(pv) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) else {
            return String::new();
        };
        match PropVariantToStringAlloc(&pv) {
            Ok(pwstr) => {
                let s = pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pwstr.0 as *const c_void));
                s
            }
            Err(_) => String::new(),
        }
    }
}

fn enumerate(capture: bool) -> Vec<Endpoint> {
    ensure_com();
    let mut out = Vec::new();
    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return out;
        };
        let flow = if capture { eCapture } else { eRender };
        let Ok(coll) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = coll.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(pw_id) = dev.GetId() else { continue };
            let id = pw_id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw_id.0 as *const c_void));
            let name = read_friendly_name(&dev);
            if !id.is_empty() {
                out.push(Endpoint { id, name });
            }
        }
    }
    out
}

pub fn find_cable_mic() -> Option<Endpoint> {
    enumerate(true).into_iter().find(|e| e.is_cable_mic())
}

pub fn find_cable_speaker() -> Option<Endpoint> {
    enumerate(false).into_iter().find(|e| e.is_cable_speaker())
}

pub fn get_default_mic() -> Option<Endpoint> {
    ensure_com();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = enumerator.GetDefaultAudioEndpoint(eCapture, eMultimedia).ok()?;
        let pw_id = dev.GetId().ok()?;
        let id = pw_id.to_string().ok()?;
        CoTaskMemFree(Some(pw_id.0 as *const c_void));
        let name = read_friendly_name(&dev);
        Some(Endpoint { id, name })
    }
}

pub fn find_real_mic(preferred_id: Option<&str>) -> Option<Endpoint> {
    let caps = enumerate(true);
    if let Some(pid) = preferred_id {
        if let Some(ep) = caps.iter().find(|e| e.id == pid && !e.is_cable_mic()) {
            return Some(ep.clone());
        }
    }
    if let Some(cur) = get_default_mic() {
        if !cur.is_cable_mic() {
            return Some(cur);
        }
    }
    caps.into_iter()
        .find(|e| !e.is_cable_mic() && !e.name.contains("立体声混音") && !e.name.contains("Stereo Mix"))
}

pub fn set_default_mic(device_id: &str) -> anyhow::Result<()> {
    let pc = PolicyConfigHandle::new()?;
    pc.set_default_endpoint(device_id)?;
    let now = get_default_mic()
        .map(|e| e.id)
        .unwrap_or_default();
    if now != device_id {
        anyhow::bail!("切换默认录音设备后校验失败（当前仍是 {now}）");
    }
    Ok(())
}

pub fn ensure_cable_format(
    backup_path: &Path,
    rate: u32,
    bits: u16,
    channels: u16,
    fix: bool,
) -> FormatCheckResult {
    let mic = find_cable_mic();
    let spk = find_cable_speaker();
    if mic.is_none() || spk.is_none() {
        return FormatCheckResult {
            ok: false,
            changed: false,
            message: Some("未找到 VB-Cable 端点".into()),
        };
    }
    let pc = match PolicyConfigHandle::new() {
        Ok(p) => p,
        Err(e) => {
            return FormatCheckResult {
                ok: false,
                changed: false,
                message: Some(format!("CABLE 格式检查失败：{e}")),
            }
        }
    };

    let mut backup: BTreeMap<String, FormatInfo> = fs::read_to_string(backup_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut ok = true;
    let mut changed = false;
    let mut bad_parts: Vec<String> = Vec::new();

    for (label, ep) in [
        ("CABLE Output", mic.unwrap()),
        ("CABLE Input", spk.unwrap()),
    ] {
        let Ok(before) = pc.get_device_format(&ep.id) else {
            ok = false;
            bad_parts.push(format!("{label} 读取格式失败"));
            continue;
        };
        let mut is_ok = before.rate == rate && before.bits == bits && before.channels == channels;
        if !is_ok && fix {
            backup.entry(ep.id.clone()).or_insert(before);
            if pc.set_device_format(&ep.id, rate, bits, channels).is_ok() {
                if let Ok(after) = pc.get_device_format(&ep.id) {
                    is_ok = after.rate == rate && after.bits == bits && after.channels == channels;
                    if is_ok {
                        changed = true;
                    } else {
                        bad_parts.push(format!("{label} 当前 {}Hz/{}bit", after.rate, after.bits));
                    }
                }
            } else {
                bad_parts.push(format!("{label} 设置 48kHz/16bit 失败"));
            }
        } else if !is_ok {
            bad_parts.push(format!("{label} 当前 {}Hz/{}bit", before.rate, before.bits));
        }
        ok = ok && is_ok;
    }

    if !backup.is_empty() && fix {
        if let Ok(json) = serde_json::to_string_pretty(&backup) {
            let _ = fs::write(backup_path, json);
        }
    }

    FormatCheckResult {
        ok,
        changed,
        message: if bad_parts.is_empty() {
            None
        } else {
            Some(format!("CABLE 端点格式非 48kHz/16bit（{}）", bad_parts.join("；")))
        },
    }
}

/// 启动时自动将 CABLE Input / CABLE Output 音量拉满到 100%（0 dB）并取消静音，防止小声。
pub fn ensure_cable_volumes_max() {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    ensure_com();
    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        for flow in [eRender, eCapture] {
            let Ok(coll) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
                continue;
            };
            let count = coll.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(dev) = coll.Item(i) else { continue };
                let name = read_friendly_name(&dev).to_lowercase();
                if name.contains(CABLE_MIC_KEYWORD) || name.contains(CABLE_SPK_KEYWORD) {
                    if let Ok(vol) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                        let _ = vol.SetMute(false, ptr::null());
                        let _ = vol.SetMasterVolumeLevelScalar(1.0, ptr::null());
                    }
                }
            }
        }
    }
}
