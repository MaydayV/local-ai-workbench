use std::sync::atomic::{compiler_fence, Ordering};

use secrecy::{ExposeSecret, SecretString};

use crate::{CoreError, Result};

pub const KEYCHAIN_SERVICE: &str = "local-ai-workbench";
pub const KEYCHAIN_ACCOUNT: &str = "llm_api_key";
pub const KEYCHAIN_ACCESS_GROUP_ENV: &str = "WORKBENCH_KEYCHAIN_GROUP";

pub fn configured_keychain_access_group() -> Option<String> {
    std::env::var(KEYCHAIN_ACCESS_GROUP_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusively borrowed mutable reference to a `u8`.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

fn zeroize_string(s: &mut String) {
    // SAFETY: Overwriting every byte with 0u8 (ASCII NUL) preserves valid UTF-8.
    let bytes = unsafe { s.as_bytes_mut() };
    zeroize_bytes(bytes);
    s.clear();
}

fn bytes_to_secret_string(bytes: &mut Vec<u8>) -> Result<SecretString> {
    let res = match std::str::from_utf8(bytes) {
        Ok(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(CoreError::Keychain("keychain item is empty".into()))
            } else {
                Ok(SecretString::new(trimmed.to_owned()))
            }
        }
        Err(_) => Err(CoreError::Keychain(
            "keychain item is not valid UTF-8".into(),
        )),
    };
    zeroize_bytes(bytes);
    bytes.clear();
    res
}

pub fn get_llm_api_key() -> Result<SecretString> {
    let group = configured_keychain_access_group();
    get_llm_api_key_with_group(group.as_deref())
}

pub fn get_llm_api_key_with_group(access_group: Option<&str>) -> Result<SecretString> {
    if let Ok(mut val) = std::env::var("LLM_API_KEY") {
        let trimmed = val.trim().to_owned();
        zeroize_string(&mut val);
        if !trimmed.is_empty() {
            return Ok(SecretString::new(trimmed));
        }
    }

    #[cfg(target_os = "macos")]
    {
        let group = access_group.map(str::trim).filter(|g| !g.is_empty());
        if let Some(group) = group {
            match dp_keychain::get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, group) {
                Ok(mut bytes) => return bytes_to_secret_string(&mut bytes),
                Err(status)
                    if status == dp_keychain::ERR_SEC_MISSING_ENTITLEMENT
                        || status == dp_keychain::ERR_SEC_ITEM_NOT_FOUND => {}
                Err(status) => {
                    return Err(CoreError::Keychain(format!(
                        "failed to read Data Protection Keychain item (OSStatus {status})"
                    )));
                }
            }
        }

        let mut bytes =
            security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
                .map_err(|e| CoreError::Keychain(format!("failed to read keychain item: {e}")))?;
        bytes_to_secret_string(&mut bytes)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = access_group;
        Err(CoreError::Keychain(
            "LLM_API_KEY not set and macOS Keychain unavailable".into(),
        ))
    }
}

pub fn set_llm_api_key(secret: &SecretString) -> Result<()> {
    let group = configured_keychain_access_group();
    set_llm_api_key_with_group(secret, group.as_deref())
}

pub fn set_llm_api_key_with_group(secret: &SecretString, access_group: Option<&str>) -> Result<()> {
    let val = secret.expose_secret().trim();
    if val.is_empty() {
        return Err(CoreError::InvalidInput(
            "LLM API key must not be empty".into(),
        ));
    }

    #[cfg(target_os = "macos")]
    {
        let group = access_group.map(str::trim).filter(|g| !g.is_empty());
        if let Some(group) = group {
            match dp_keychain::set_generic_password(
                KEYCHAIN_SERVICE,
                KEYCHAIN_ACCOUNT,
                group,
                val.as_bytes(),
            ) {
                Ok(()) => return Ok(()),
                Err(dp_keychain::ERR_SEC_MISSING_ENTITLEMENT) => {}
                Err(status) => {
                    return Err(CoreError::Keychain(format!(
                        "failed to store Data Protection Keychain item (OSStatus {status})"
                    )));
                }
            }
        }

        security_framework::passwords::set_generic_password(
            KEYCHAIN_SERVICE,
            KEYCHAIN_ACCOUNT,
            val.as_bytes(),
        )
        .map_err(|e| CoreError::Keychain(format!("failed to store keychain item: {e}")))?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (val, access_group);
        Err(CoreError::Keychain(
            "macOS Keychain unavailable on this platform".into(),
        ))
    }
}

pub fn delete_llm_api_key() -> Result<()> {
    let group = configured_keychain_access_group();
    delete_llm_api_key_with_group(group.as_deref())
}

const ERR_SEC_ITEM_NOT_FOUND_CODE: i32 = -25300;
const ERR_SEC_MISSING_ENTITLEMENT_CODE: i32 = -34018;

fn delete_keychain_entries<DpFn, LegacyFn>(
    has_group: bool,
    delete_dp: DpFn,
    delete_legacy: LegacyFn,
) -> Result<()>
where
    DpFn: FnOnce() -> std::result::Result<(), i32>,
    LegacyFn: FnOnce() -> std::result::Result<(), (i32, String)>,
{
    if has_group {
        match delete_dp() {
            Ok(()) | Err(ERR_SEC_MISSING_ENTITLEMENT_CODE) | Err(ERR_SEC_ITEM_NOT_FOUND_CODE) => {}
            Err(status) => {
                return Err(CoreError::Keychain(format!(
                    "failed to delete Data Protection Keychain item (OSStatus {status})"
                )));
            }
        }
    }

    match delete_legacy() {
        Ok(()) => Ok(()),
        Err((ERR_SEC_ITEM_NOT_FOUND_CODE, _)) => Ok(()),
        Err((_, msg)) => Err(CoreError::Keychain(format!(
            "failed to delete keychain item: {msg}"
        ))),
    }
}

pub fn delete_llm_api_key_with_group(access_group: Option<&str>) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let group = access_group.map(str::trim).filter(|g| !g.is_empty());
        delete_keychain_entries(
            group.is_some(),
            || match group {
                Some(g) => {
                    dp_keychain::delete_generic_password(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, g)
                }
                None => Ok(()),
            },
            || {
                security_framework::passwords::delete_generic_password(
                    KEYCHAIN_SERVICE,
                    KEYCHAIN_ACCOUNT,
                )
                .map_err(|e| (e.code(), e.to_string()))
            },
        )
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = access_group;
        Err(CoreError::Keychain(
            "macOS Keychain unavailable on this platform".into(),
        ))
    }
}

pub fn has_llm_api_key() -> bool {
    get_llm_api_key().is_ok()
}

#[cfg(target_os = "macos")]
mod dp_keychain {
    use std::ffi::c_void;
    use std::ptr;

    pub const ERR_SEC_SUCCESS: i32 = 0;
    pub const ERR_SEC_PARAM: i32 = -50;
    pub const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
    pub const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    pub const ERR_SEC_MISSING_ENTITLEMENT: i32 = -34018;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    type CfTypeRef = *const c_void;
    type CfAllocatorRef = *const c_void;
    type CfDictionaryRef = *const c_void;
    type CfStringRef = *const c_void;
    type CfDataRef = *const c_void;
    type CfBooleanRef = *const c_void;
    type CfTypeId = usize;
    type CfIndex = isize;
    type OsStatus = i32;

    #[repr(C)]
    struct CfDictCallbacks {
        _opaque: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CfBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: CfDictCallbacks;
        static kCFTypeDictionaryValueCallBacks: CfDictCallbacks;

        fn CFRelease(cf: CfTypeRef);
        fn CFGetTypeID(cf: CfTypeRef) -> CfTypeId;

        fn CFStringCreateWithBytes(
            alloc: CfAllocatorRef,
            bytes: *const u8,
            num_bytes: CfIndex,
            encoding: u32,
            is_external_representation: u8,
        ) -> CfStringRef;

        fn CFDataCreate(alloc: CfAllocatorRef, bytes: *const u8, length: CfIndex) -> CfDataRef;
        fn CFDataGetLength(the_data: CfDataRef) -> CfIndex;
        fn CFDataGetBytePtr(the_data: CfDataRef) -> *const u8;
        fn CFDataGetTypeID() -> CfTypeId;

        fn CFDictionaryCreate(
            allocator: CfAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: CfIndex,
            key_callbacks: *const CfDictCallbacks,
            value_callbacks: *const CfDictCallbacks,
        ) -> CfDictionaryRef;
    }

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: CfStringRef;
        static kSecClassGenericPassword: CfStringRef;
        static kSecAttrService: CfStringRef;
        static kSecAttrAccount: CfStringRef;
        static kSecAttrAccessGroup: CfStringRef;
        static kSecUseDataProtectionKeychain: CfStringRef;
        static kSecReturnData: CfStringRef;
        static kSecValueData: CfStringRef;

        fn SecItemCopyMatching(query: CfDictionaryRef, result: *mut CfTypeRef) -> OsStatus;
        fn SecItemAdd(attributes: CfDictionaryRef, result: *mut CfTypeRef) -> OsStatus;
        fn SecItemUpdate(query: CfDictionaryRef, attributes_to_update: CfDictionaryRef)
            -> OsStatus;
        fn SecItemDelete(query: CfDictionaryRef) -> OsStatus;
    }

    struct CfOwned(CfTypeRef);

    impl CfOwned {
        fn new(ptr: CfTypeRef) -> std::result::Result<Self, OsStatus> {
            if ptr.is_null() {
                Err(ERR_SEC_PARAM)
            } else {
                Ok(Self(ptr))
            }
        }

        fn as_ptr(&self) -> CfTypeRef {
            self.0
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was created following the CoreFoundation Create Rule and is non-null.
                unsafe {
                    CFRelease(self.0);
                }
            }
        }
    }

    fn cf_string(s: &str) -> std::result::Result<CfOwned, OsStatus> {
        let len = CfIndex::try_from(s.len()).map_err(|_| ERR_SEC_PARAM)?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes; null allocator selects default.
        let raw = unsafe {
            CFStringCreateWithBytes(ptr::null(), s.as_ptr(), len, K_CF_STRING_ENCODING_UTF8, 0)
        };
        CfOwned::new(raw)
    }

    fn cf_data(bytes: &[u8]) -> std::result::Result<CfOwned, OsStatus> {
        let len = CfIndex::try_from(bytes.len()).map_err(|_| ERR_SEC_PARAM)?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes; null allocator selects default.
        let raw = unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), len) };
        CfOwned::new(raw)
    }

    fn cf_dict(
        keys: &[*const c_void],
        values: &[*const c_void],
    ) -> std::result::Result<CfOwned, OsStatus> {
        if keys.len() != values.len() {
            return Err(ERR_SEC_PARAM);
        }
        let count = CfIndex::try_from(keys.len()).map_err(|_| ERR_SEC_PARAM)?;
        // SAFETY: All key/value entries are valid CFTypeRefs for the duration of CFDictionaryCreate,
        // which retains them using standard CFType callbacks.
        let raw = unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                count,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        };
        CfOwned::new(raw)
    }

    pub fn get_generic_password(
        service: &str,
        account: &str,
        access_group: &str,
    ) -> std::result::Result<Vec<u8>, OsStatus> {
        let cf_service = cf_string(service)?;
        let cf_account = cf_string(account)?;
        let cf_group = cf_string(access_group)?;

        // SAFETY: Framework extern statics are initialized constant CFTypeRefs.
        let (keys, values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrAccessGroup,
                    kSecUseDataProtectionKeychain,
                    kSecReturnData,
                ],
                [
                    kSecClassGenericPassword,
                    cf_service.as_ptr(),
                    cf_account.as_ptr(),
                    cf_group.as_ptr(),
                    kCFBooleanTrue,
                    kCFBooleanTrue,
                ],
            )
        };
        let query = cf_dict(&keys, &values)?;

        let mut ret: CfTypeRef = ptr::null();
        // SAFETY: `query` is a valid CFDictionaryRef and `ret` is a valid out-pointer.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), &mut ret) };
        if status != ERR_SEC_SUCCESS {
            return Err(status);
        }

        // SecItemCopyMatching transfers ownership of `ret` per the Create Rule.
        let owned_ret = CfOwned::new(ret)?;
        // SAFETY: `owned_ret` is non-null and valid until dropped at end of scope.
        let type_id = unsafe { CFGetTypeID(owned_ret.as_ptr()) };
        // SAFETY: CFDataGetTypeID has no preconditions.
        if type_id != unsafe { CFDataGetTypeID() } {
            return Err(ERR_SEC_PARAM);
        }
        // SAFETY: Verified `owned_ret` is a CFDataRef.
        let len = unsafe { CFDataGetLength(owned_ret.as_ptr()) };
        let len_usize = usize::try_from(len).map_err(|_| ERR_SEC_PARAM)?;
        let mut out = Vec::with_capacity(len_usize);
        if len_usize > 0 {
            // SAFETY: Verified `owned_ret` is a non-empty CFDataRef.
            let ptr = unsafe { CFDataGetBytePtr(owned_ret.as_ptr()) };
            if ptr.is_null() {
                return Err(ERR_SEC_PARAM);
            }
            // SAFETY: `ptr` points to `len_usize` valid bytes owned by `owned_ret`.
            let slice = unsafe { std::slice::from_raw_parts(ptr, len_usize) };
            out.extend_from_slice(slice);
        }
        Ok(out)
    }

    pub fn set_generic_password(
        service: &str,
        account: &str,
        access_group: &str,
        password: &[u8],
    ) -> std::result::Result<(), OsStatus> {
        let cf_service = cf_string(service)?;
        let cf_account = cf_string(account)?;
        let cf_group = cf_string(access_group)?;
        let cf_secret = cf_data(password)?;

        // SAFETY: Framework extern statics are initialized constant CFTypeRefs.
        let (add_keys, add_values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrAccessGroup,
                    kSecUseDataProtectionKeychain,
                    kSecValueData,
                ],
                [
                    kSecClassGenericPassword,
                    cf_service.as_ptr(),
                    cf_account.as_ptr(),
                    cf_group.as_ptr(),
                    kCFBooleanTrue,
                    cf_secret.as_ptr(),
                ],
            )
        };
        let add_dict = cf_dict(&add_keys, &add_values)?;

        // SAFETY: `add_dict` is a valid CFDictionaryRef; null result pointer is permitted.
        let status = unsafe { SecItemAdd(add_dict.as_ptr(), ptr::null_mut()) };
        if status == ERR_SEC_SUCCESS {
            return Ok(());
        }
        if status != ERR_SEC_DUPLICATE_ITEM {
            return Err(status);
        }

        let query_dict = cf_dict(&add_keys[..5], &add_values[..5])?;
        let update_dict = cf_dict(&add_keys[5..], &add_values[5..])?;
        // SAFETY: Both dictionaries are valid CFDictionaryRefs.
        let upd_status = unsafe { SecItemUpdate(query_dict.as_ptr(), update_dict.as_ptr()) };
        if upd_status == ERR_SEC_SUCCESS {
            Ok(())
        } else {
            Err(upd_status)
        }
    }

    pub fn delete_generic_password(
        service: &str,
        account: &str,
        access_group: &str,
    ) -> std::result::Result<(), OsStatus> {
        let cf_service = cf_string(service)?;
        let cf_account = cf_string(account)?;
        let cf_group = cf_string(access_group)?;

        // SAFETY: Framework extern statics are initialized constant CFTypeRefs.
        let (keys, values) = unsafe {
            (
                [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrAccessGroup,
                    kSecUseDataProtectionKeychain,
                ],
                [
                    kSecClassGenericPassword,
                    cf_service.as_ptr(),
                    cf_account.as_ptr(),
                    cf_group.as_ptr(),
                    kCFBooleanTrue,
                ],
            )
        };
        let query = cf_dict(&keys, &values)?;
        // SAFETY: `query` is a valid CFDictionaryRef.
        let status = unsafe { SecItemDelete(query.as_ptr()) };
        if status == ERR_SEC_SUCCESS {
            Ok(())
        } else {
            Err(status)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn bytes_to_secret_string_zeroizes_intermediate_buffer() {
        let mut raw = b"  demo-secret-key-0001 \n".to_vec();
        let cap = raw.capacity();
        assert!(cap >= raw.len());
        let secret = bytes_to_secret_string(&mut raw).unwrap();
        assert_eq!(secret.expose_secret(), "demo-secret-key-0001");
        assert!(raw.is_empty());

        // Error paths also zeroize and clear the intermediate buffer.
        let mut bad = vec![0xff, 0xfe, 0xfd];
        assert!(bytes_to_secret_string(&mut bad).is_err());
        assert!(bad.is_empty());

        let mut buf = b"sensitive".to_vec();
        zeroize_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn delete_keychain_entries_clears_both_stores_and_prevents_resurrection() {
        // 1. Both DP and legacy exist -> BOTH closures invoked so legacy cannot resurrect key.
        let mut dp_called = false;
        let mut legacy_called = false;
        delete_keychain_entries(
            true,
            || {
                dp_called = true;
                Ok(())
            },
            || {
                legacy_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(dp_called && legacy_called);

        // 2. Only DP existed (legacy returns errSecItemNotFound) -> succeeds.
        let mut legacy_checked = false;
        delete_keychain_entries(
            true,
            || Ok(()),
            || {
                legacy_checked = true;
                Err((ERR_SEC_ITEM_NOT_FOUND_CODE, "item not found".into()))
            },
        )
        .unwrap();
        assert!(legacy_checked);

        // 3. Only legacy existed (DP returns item not found / missing entitlement) -> succeeds.
        for dp_err in [
            ERR_SEC_ITEM_NOT_FOUND_CODE,
            ERR_SEC_MISSING_ENTITLEMENT_CODE,
        ] {
            delete_keychain_entries(true, || Err(dp_err), || Ok(())).unwrap();
        }

        // 4. Neither keychain has the item -> idempotent Ok(()).
        delete_keychain_entries(
            true,
            || Err(ERR_SEC_ITEM_NOT_FOUND_CODE),
            || Err((ERR_SEC_ITEM_NOT_FOUND_CODE, "not found".into())),
        )
        .unwrap();
        delete_keychain_entries(
            false,
            || panic!("DP must not be called without access group"),
            || Err((ERR_SEC_ITEM_NOT_FOUND_CODE, "not found".into())),
        )
        .unwrap();

        // 5. Real unexpected DP or legacy failures still fail closed.
        assert!(delete_keychain_entries(true, || Err(-25293), || Ok(())).is_err());
        assert!(
            delete_keychain_entries(true, || Ok(()), || Err((-25293, "auth failed".into())))
                .is_err()
        );
    }
}
