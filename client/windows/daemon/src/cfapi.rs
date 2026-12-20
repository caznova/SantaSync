//! Windows Cloud Files API (`cldapi.dll`) dynamic sync-root integration for on-demand
//! Windows Explorer placeholders.
//!
//! `cldapi.dll` is loaded from `%SystemRoot%\System32` via `LoadLibraryExW` with
//! `LOAD_LIBRARY_SEARCH_SYSTEM32` (preventing DLL planting). Placeholders are populated
//! lazily on directory open (`CF_POPULATION_POLICY_PARTIAL`) and hydrated in memory via
//! `Vault::open_file` + `CfExecute(CF_OPERATION_TYPE_TRANSFER_DATA)` with zero plaintext
//! temporary files on disk.

use crate::cfapi_abi::{
    CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA,
    CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS, CF_CALLBACK_TYPE_NONE, CF_HARDLINK_POLICY_NONE,
    CF_HYDRATION_POLICY_FULL, CF_INSYNC_POLICY_TRACK_ALL, CF_OPERATION_TYPE_TRANSFER_DATA,
    CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS, CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
    CF_POPULATION_POLICY_PARTIAL, CfHydrationPolicy, CfPlaceholderCreateInfo, CfPopulationPolicy,
    CfSyncPolicies, CfSyncRegistration, Guid, PlaceholderIdentity, build_directory_placeholders,
    hydrate_placeholder_range,
};
use anyhow::{Result, bail, ensure};
use ssync_core::{ROOT_ID, Vault};
use std::{
    collections::HashMap,
    ffi::c_void,
    fs,
    mem::size_of,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    ptr,
    sync::{Arc, Mutex, OnceLock},
};
use windows_sys::Win32::{
    Foundation::HMODULE,
    System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
};

type HRESULT = i32;
const S_OK: HRESULT = 0;
const E_FAIL: HRESULT = 0x8000_4005u32 as i32;
const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct CfConnectionKey(i64);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CfTransferKey(i64);

#[repr(C)]
struct CfCallbackInfo {
    struct_size: u32,
    _pad0: u32,
    connection_key: CfConnectionKey,
    callback_context: *mut c_void,
    volume_guid_path: *const u16,
    volume_dos_path: *const u16,
    volume_serial_number: u32,
    _pad1: u32,
    sync_root_file_id: i64,
    sync_root_identity: *const u8,
    sync_root_identity_length: u32,
    _pad2: u32,
    file_id: i64,
    file_size: i64,
    file_identity: *const u8,
    file_identity_length: u32,
    _pad3: u32,
    normalized_path: *const u16,
    transfer_key: CfTransferKey,
    priority_hint: u8,
    _pad4: [u8; 7],
    correlation_vector: *const c_void,
    process_info: *const c_void,
    request_key: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CfFetchDataParams {
    flags: u32,
    _pad: u32,
    required_file_offset: i64,
    required_length: i64,
    optional_file_offset: i64,
    optional_length: i64,
    last_dehydration_time: i64,
    last_dehydration_reason: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CfFetchPlaceholdersParams {
    flags: u32,
    _pad: u32,
    pattern: *const u16,
}

#[repr(C)]
union CfCallbackParamsUnion {
    fetch_data: CfFetchDataParams,
    fetch_placeholders: CfFetchPlaceholdersParams,
}

#[repr(C)]
struct CfCallbackParameters {
    param_size: u32,
    _pad: u32,
    u: CfCallbackParamsUnion,
}

type CfCallbackFn = unsafe extern "system" fn(*const CfCallbackInfo, *const CfCallbackParameters);

#[repr(C)]
struct CfCallbackRegistration {
    callback_type: i32,
    _pad: u32,
    callback: Option<CfCallbackFn>,
}

#[repr(C)]
struct CfOperationInfo {
    struct_size: u32,
    operation_type: i32,
    connection_key: CfConnectionKey,
    transfer_key: CfTransferKey,
    correlation_vector: *const c_void,
    sync_status: *const c_void,
    request_key: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CfTransferDataOp {
    flags: u32,
    completion_status: i32,
    buffer: *const c_void,
    offset: i64,
    length: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CfTransferPlaceholdersOp {
    flags: u32,
    completion_status: i32,
    placeholder_total_count: i64,
    placeholder_array: *mut CfPlaceholderCreateInfo,
    placeholder_count: u32,
    entries_processed: u32,
}

#[repr(C)]
union CfOperationParamsUnion {
    transfer_data: CfTransferDataOp,
    transfer_placeholders: CfTransferPlaceholdersOp,
}

#[repr(C)]
struct CfOperationParameters {
    param_size: u32,
    _pad: u32,
    u: CfOperationParamsUnion,
}

type FnCfRegisterSyncRoot = unsafe extern "system" fn(
    *const u16,
    *const CfSyncRegistration,
    *const CfSyncPolicies,
    u32,
) -> HRESULT;
type FnCfUnregisterSyncRoot = unsafe extern "system" fn(*const u16) -> HRESULT;
type FnCfConnectSyncRoot = unsafe extern "system" fn(
    *const u16,
    *const CfCallbackRegistration,
    *const c_void,
    u32,
    *mut CfConnectionKey,
) -> HRESULT;
type FnCfDisconnectSyncRoot = unsafe extern "system" fn(CfConnectionKey) -> HRESULT;
type FnCfExecute =
    unsafe extern "system" fn(*const CfOperationInfo, *mut CfOperationParameters) -> HRESULT;

struct CldApi {
    register_sync_root: FnCfRegisterSyncRoot,
    unregister_sync_root: FnCfUnregisterSyncRoot,
    connect_sync_root: FnCfConnectSyncRoot,
    disconnect_sync_root: FnCfDisconnectSyncRoot,
    execute: FnCfExecute,
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

impl CldApi {
    fn get() -> Result<&'static Self> {
        static API: OnceLock<std::result::Result<CldApi, String>> = OnceLock::new();
        match API.get_or_init(Self::load) {
            Ok(api) => Ok(api),
            Err(msg) => bail!("{msg}"),
        }
    }

    fn load() -> std::result::Result<Self, String> {
        let dll_name = wide_nul("cldapi.dll");
        let module: HMODULE =
            unsafe { LoadLibraryExW(dll_name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Err("cldapi.dll unavailable on this Windows edition".into());
        }
        unsafe fn sym<T>(m: HMODULE, name: &[u8]) -> std::result::Result<T, String> {
            let p = unsafe { GetProcAddress(m, name.as_ptr()) }
                .ok_or_else(|| format!("missing symbol in cldapi.dll"))?;
            Ok(unsafe { std::mem::transmute_copy(&p) })
        }
        unsafe {
            Ok(Self {
                register_sync_root: sym(module, b"CfRegisterSyncRoot\0")?,
                unregister_sync_root: sym(module, b"CfUnregisterSyncRoot\0")?,
                connect_sync_root: sym(module, b"CfConnectSyncRoot\0")?,
                disconnect_sync_root: sym(module, b"CfDisconnectSyncRoot\0")?,
                execute: sym(module, b"CfExecute\0")?,
            })
        }
    }
}

static ACTIVE_CONNECTIONS: OnceLock<Mutex<HashMap<i64, Vault>>> = OnceLock::new();

fn connections() -> &'static Mutex<HashMap<i64, Vault>> {
    ACTIVE_CONNECTIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe extern "system" fn on_fetch_placeholders(
    info: *const CfCallbackInfo,
    _params: *const CfCallbackParameters,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        let Some(info) = info.as_ref() else { return };
        let Ok(api) = CldApi::get() else { return };
        let vault = connections().lock().ok().and_then(|m| m.get(&info.connection_key.0).cloned());
        let dir_id = if info.file_identity.is_null() || info.file_identity_length == 0 {
            Some(ROOT_ID.to_owned())
        } else {
            let bytes = std::slice::from_raw_parts(info.file_identity, info.file_identity_length as usize);
            PlaceholderIdentity::decode(bytes).ok().map(|id| id.node_id_hex())
        };
        let result = match (vault, dir_id) {
            (Some(v), Some(id)) => build_directory_placeholders(&v, &id),
            _ => Err(anyhow::anyhow!("vault unavailable")),
        };
        let op_info = CfOperationInfo {
            struct_size: size_of::<CfOperationInfo>() as u32,
            operation_type: CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS,
            connection_key: info.connection_key,
            transfer_key: info.transfer_key,
            correlation_vector: info.correlation_vector,
            sync_status: ptr::null(),
            request_key: info.request_key,
        };
        match result {
            Ok(specs) => {
                let mut raw_entries: Vec<CfPlaceholderCreateInfo> = specs
                    .iter()
                    .map(|s| CfPlaceholderCreateInfo {
                        relative_file_name: s.wide_name.as_ptr(),
                        fs_metadata: s.metadata,
                        file_identity: s.identity_bytes.as_ptr(),
                        file_identity_length: s.identity_bytes.len() as u32,
                        flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
                        result: S_OK,
                        create_usn: 0,
                    })
                    .collect();
                let count = raw_entries.len() as u32;
                let mut op_params = CfOperationParameters {
                    param_size: (8 + size_of::<CfTransferPlaceholdersOp>()) as u32,
                    _pad: 0,
                    u: CfOperationParamsUnion {
                        transfer_placeholders: CfTransferPlaceholdersOp {
                            flags: 0,
                            completion_status: S_OK,
                            placeholder_total_count: count as i64,
                            placeholder_array: if count == 0 {
                                ptr::null_mut()
                            } else {
                                raw_entries.as_mut_ptr()
                            },
                            placeholder_count: count,
                            entries_processed: 0,
                        },
                    },
                };
                let _ = (api.execute)(&op_info, &mut op_params);
            }
            Err(_) => {
                let mut op_params = CfOperationParameters {
                    param_size: (8 + size_of::<CfTransferPlaceholdersOp>()) as u32,
                    _pad: 0,
                    u: CfOperationParamsUnion {
                        transfer_placeholders: CfTransferPlaceholdersOp {
                            flags: 0,
                            completion_status: STATUS_UNSUCCESSFUL,
                            placeholder_total_count: 0,
                            placeholder_array: ptr::null_mut(),
                            placeholder_count: 0,
                            entries_processed: 0,
                        },
                    },
                };
                let _ = (api.execute)(&op_info, &mut op_params);
            }
        }
    }));
}

unsafe extern "system" fn on_fetch_data(
    info: *const CfCallbackInfo,
    params: *const CfCallbackParameters,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        let (Some(info), Some(params)) = (info.as_ref(), params.as_ref()) else {
            return;
        };
        let Ok(api) = CldApi::get() else { return };
        let fetch = params.u.fetch_data;
        let req_offset = fetch.required_file_offset.max(0) as u64;
        let req_total = fetch.required_length.max(0) as u64;

        let vault = connections().lock().ok().and_then(|m| m.get(&info.connection_key.0).cloned());
        let ident = (!info.file_identity.is_null() && info.file_identity_length > 0).then(|| {
            let bytes = std::slice::from_raw_parts(info.file_identity, info.file_identity_length as usize);
            PlaceholderIdentity::decode(bytes).ok()
        }).flatten();

        let op_info = CfOperationInfo {
            struct_size: size_of::<CfOperationInfo>() as u32,
            operation_type: CF_OPERATION_TYPE_TRANSFER_DATA,
            connection_key: info.connection_key,
            transfer_key: info.transfer_key,
            correlation_vector: info.correlation_vector,
            sync_status: ptr::null(),
            request_key: info.request_key,
        };

        let Some((vault, ident)) = vault.zip(ident) else {
            let mut fail_params = CfOperationParameters {
                param_size: (8 + size_of::<CfTransferDataOp>()) as u32,
                _pad: 0,
                u: CfOperationParamsUnion {
                    transfer_data: CfTransferDataOp {
                        flags: 0,
                        completion_status: STATUS_UNSUCCESSFUL,
                        buffer: ptr::null(),
                        offset: req_offset as i64,
                        length: 0,
                    },
                },
            };
            let _ = (api.execute)(&op_info, &mut fail_params);
            return;
        };

        const CHUNK_TRANSFER: u64 = 4 * 1024 * 1024;
        let mut cursor = req_offset;
        let mut remaining = req_total;
        while remaining > 0 {
            let step = remaining.min(CHUNK_TRANSFER);
            match hydrate_placeholder_range(&vault, &ident, cursor, step) {
                Ok(plain) => {
                    let mut ok_params = CfOperationParameters {
                        param_size: (8 + size_of::<CfTransferDataOp>()) as u32,
                        _pad: 0,
                        u: CfOperationParamsUnion {
                            transfer_data: CfTransferDataOp {
                                flags: 0,
                                completion_status: S_OK,
                                buffer: plain.as_ptr() as *const c_void,
                                offset: cursor as i64,
                                length: plain.len() as i64,
                            },
                        },
                    };
                    let hr = (api.execute)(&op_info, &mut ok_params);
                    if hr < 0 || plain.is_empty() {
                        break;
                    }
                    cursor = cursor.saturating_add(plain.len() as u64);
                    remaining = remaining.saturating_sub(plain.len() as u64);
                }
                Err(_) => {
                    let mut err_params = CfOperationParameters {
                        param_size: (8 + size_of::<CfTransferDataOp>()) as u32,
                        _pad: 0,
                        u: CfOperationParamsUnion {
                            transfer_data: CfTransferDataOp {
                                flags: 0,
                                completion_status: E_FAIL,
                                buffer: ptr::null(),
                                offset: cursor as i64,
                                length: 0,
                            },
                        },
                    };
                    let _ = (api.execute)(&op_info, &mut err_params);
                    break;
                }
            }
        }
    }));
}

unsafe extern "system" fn on_cancel_fetch_data(
    _info: *const CfCallbackInfo,
    _params: *const CfCallbackParameters,
) {
}

pub struct CloudFilesMount {
    sync_root_path: String,
    wide_root: Vec<u16>,
    connection_key: CfConnectionKey,
}

impl CloudFilesMount {
    pub fn start(vault: Vault, sync_root_path: String) -> Result<Self> {
        let api = CldApi::get()?;
        fs::create_dir_all(&sync_root_path)?;
        ssync_win32::lock_private_dacl(Path::new(&sync_root_path))?;

        let wide_root = wide_nul(&sync_root_path);
        let provider_name = wide_nul("sSync Encrypted Cloud Drive");
        let provider_ver = wide_nul("1.0");
        let root_identity = b"sSync-CfApi-SyncRoot-v1";

        let reg = CfSyncRegistration {
            struct_size: size_of::<CfSyncRegistration>() as u32,
            _pad0: 0,
            provider_name: provider_name.as_ptr(),
            provider_version: provider_ver.as_ptr(),
            sync_root_identity: root_identity.as_ptr(),
            sync_root_identity_length: root_identity.len() as u32,
            _pad1: 0,
            file_identity: ptr::null(),
            file_identity_length: 0,
            provider_id: Guid {
                data1: 0x7353_7931,
                data2: 0x6366,
                data3: 0x4170,
                data4: *b"sSyncCf1",
            },
        };
        let policies = CfSyncPolicies {
            struct_size: size_of::<CfSyncPolicies>() as u32,
            hydration: CfHydrationPolicy {
                primary: CF_HYDRATION_POLICY_FULL,
                modifier: 0,
            },
            population: CfPopulationPolicy {
                primary: CF_POPULATION_POLICY_PARTIAL,
                modifier: 0,
            },
            in_sync: CF_INSYNC_POLICY_TRACK_ALL,
            hard_link: CF_HARDLINK_POLICY_NONE,
            placeholder_management: 0,
        };
        // CF_REGISTER_FLAG_UPDATE = 1
        let hr = unsafe { (api.register_sync_root)(wide_root.as_ptr(), &reg, &policies, 1) };
        ensure!(hr >= 0, "CfRegisterSyncRoot failed (HRESULT 0x{:08x})", hr as u32);

        let callbacks = [
            CfCallbackRegistration {
                callback_type: CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS,
                _pad: 0,
                callback: Some(on_fetch_placeholders),
            },
            CfCallbackRegistration {
                callback_type: CF_CALLBACK_TYPE_FETCH_DATA,
                _pad: 0,
                callback: Some(on_fetch_data),
            },
            CfCallbackRegistration {
                callback_type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
                _pad: 0,
                callback: Some(on_cancel_fetch_data),
            },
            CfCallbackRegistration {
                callback_type: CF_CALLBACK_TYPE_NONE,
                _pad: 0,
                callback: None,
            },
        ];

        let mut conn_key = CfConnectionKey::default();
        let conn_hr = unsafe {
            (api.connect_sync_root)(
                wide_root.as_ptr(),
                callbacks.as_ptr(),
                ptr::null(),
                0,
                &mut conn_key,
            )
        };
        if conn_hr < 0 {
            let _ = unsafe { (api.unregister_sync_root)(wide_root.as_ptr()) };
            bail!("CfConnectSyncRoot failed (HRESULT 0x{:08x})", conn_hr as u32);
        }
        connections().lock().unwrap().insert(conn_key.0, vault);
        let _ = Arc::new(());
        Ok(Self {
            sync_root_path,
            wide_root,
            connection_key: conn_key,
        })
    }

    pub fn mount_point(&self) -> &str {
        &self.sync_root_path
    }

    pub fn unmount(self) {
        connections().lock().unwrap().remove(&self.connection_key.0);
        if let Ok(api) = CldApi::get() {
            unsafe {
                let _ = (api.disconnect_sync_root)(self.connection_key);
                let _ = (api.unregister_sync_root)(self.wide_root.as_ptr());
            }
        }
    }
}
