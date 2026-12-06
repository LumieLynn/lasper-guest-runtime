//! Socket names shared by the guest broker and host transport.

use core::ffi::CStr;

pub const MANAGEMENT_SOCKET_NAME: &CStr = c"guest-sessions.sock";
pub const MANAGEMENT_SOCKET_NAME_STR: &str = match MANAGEMENT_SOCKET_NAME.to_str() {
    Ok(name) => name,
    Err(_) => panic!("management socket name must be UTF-8"),
};
