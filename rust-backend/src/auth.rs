//! Compatibility with the legacy Windows password format.
//!
//! Existing databases store SHA-1(mac + username + password). The selected
//! adapter must follow the same Windows API and filtering order as base/utils.py.

use sha1::{Digest, Sha1};

pub fn legacy_hash(mac: &str, username: &str, password: &str) -> String {
    let mut digest = Sha1::new();
    digest.update(mac.as_bytes());
    digest.update(username.as_bytes());
    digest.update(password.as_bytes());
    format!("{:x}", digest.finalize())
}

pub fn device_binding_fingerprint() -> Result<String, String> {
    mac_address().map(|mac| legacy_hash(&mac, "device-binding-v1", ""))
}

pub fn equal_hash(expected: &str, actual: &str) -> bool {
    if expected.len() != actual.len() { return false; }
    expected.bytes().zip(actual.bytes()).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

#[cfg(windows)]
pub fn mac_address() -> Result<String, String> {
    use std::{ffi::{c_char, c_void}, ptr};

    // Prefix of IP_ADAPTER_ADDRESSES through OperStatus. The native struct
    // includes later fields, but Windows owns the buffer and the offsets of
    // this prefix are stable on 32- and 64-bit Windows.
    #[repr(C)]
    struct Adapter {
        length: u32,
        if_index: u32,
        next: *mut Adapter,
        adapter_name: *mut c_char,
        first_unicast: *mut c_void,
        first_anycast: *mut c_void,
        first_multicast: *mut c_void,
        first_dns_server: *mut c_void,
        dns_suffix: *mut u16,
        description: *mut u16,
        friendly_name: *mut u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: i32,
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(family: u32, flags: u32, reserved: *mut c_void, addresses: *mut Adapter, size: *mut u32) -> u32;
    }
    unsafe fn wide_string(p: *const u16) -> String {
        if p.is_null() { return String::new(); }
        let mut len = 0usize;
        // A malformed system buffer should not cause unbounded scanning.
        while len < 32768 && unsafe { *p.add(len) } != 0 { len += 1; }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }

    const EXCLUDE: &[&str] = &["virtual", "hyper-v", "vmware", "virtualbox", "loopback", "teredo", "isatap", "bluetooth", "tap-windows", "Microsoft Kernel"];
    const DESCRIPTION: &[&str] = &["realtek", "intel", "broadcom", "amd", "ethernet", "gigabit", "lan", "network", "integrated", "pci", "pcie", "pci-e"];
    let mut bytes: u32 = 0;
    let first = unsafe { GetAdaptersAddresses(0, 0x10, ptr::null_mut(), ptr::null_mut(), &mut bytes) };
    if first != 111 || bytes == 0 { return Err(format!("无法读取网络适配器：Windows 错误 {first}")); }
    // Vec<usize> guarantees native alignment, unlike Vec<u8>.
    for _ in 0..3 {
        let words = (bytes as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; words];
        let head = buffer.as_mut_ptr().cast::<Adapter>();
        let result = unsafe { GetAdaptersAddresses(0, 0x10, ptr::null_mut(), head, &mut bytes) };
        if result == 111 { continue; }
        if result != 0 { return Err(format!("无法读取网络适配器：Windows 错误 {result}")); }
        let mut current = head;
        while !current.is_null() {
            let adapter = unsafe { &*current };
            if (adapter.if_type == 6 || adapter.if_type == 71)
                && adapter.physical_address_length > 0 && adapter.physical_address_length <= 8 {
                let desc = unsafe { wide_string(adapter.description) }.to_lowercase();
                let name = unsafe { wide_string(adapter.friendly_name) }.to_lowercase();
                if !EXCLUDE.iter().any(|word| desc.contains(word) || name.contains(word))
                    && DESCRIPTION.iter().any(|word| desc.contains(word)) {
                    return Ok(adapter.physical_address[..adapter.physical_address_length as usize]
                        .iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"));
                }
            }
            current = adapter.next;
        }
        return Err("找不到旧版登录所需的物理网络适配器".into());
    }
    Err("读取网络适配器时列表发生变化，请重试".into())
}

#[cfg(not(windows))]
pub fn mac_address() -> Result<String, String> {
    Err("旧版账号使用 Windows 物理网卡绑定，仅支持在原 Windows 环境登录".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_sha1_matches_python() {
        assert_eq!(legacy_hash("aa:bb:cc:dd:ee:ff", "admin", "secret"), "8ce342bc97132b7a51b3c975a1609d4ed53ac08f");
        assert!(equal_hash("abc", "abc"));
        assert!(!equal_hash("abc", "abd"));
    }
}
