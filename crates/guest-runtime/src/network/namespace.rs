//! Verifies the guest network namespace before configuring `host0`.

use core::ffi::CStr;

use crate::linux::uapi::{
    errno::{EACCES, EINVAL},
    file::STATX_INO,
    nr,
};
use crate::linux::{self, filesystem, Descriptor};
use crate::syscall::syscall3;

const NS_GET_USERNS: usize = 0xb701;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Namespace {
    pub(super) own_uts: bool,
}

impl Namespace {
    pub(super) fn check(host_netns: Option<u64>) -> Result<Self, i32> {
        let user = linux::open(c"/proc/self/ns/user", false)?;
        let net = linux::open(c"/proc/self/ns/net", false)?;
        let net_inode = filesystem::stat_fd(&net, STATX_INO)?.inode;
        if host_netns == Some(net_inode) {
            return Err(EACCES);
        }
        // The initial user namespace needs the launch network namespace inode
        // to establish that the guest uses a separate network namespace.
        let mapped = mapped_user_namespace()?;
        if !(host_netns.is_some() || mapped && owns(&user, &net)?) {
            return Err(EACCES);
        }
        let own_uts = if mapped {
            linux::open(c"/proc/self/ns/uts", false)
                .and_then(|uts| owns(&user, &uts))
                .unwrap_or(false)
        } else {
            false
        };
        Ok(Self { own_uts })
    }
}

fn owns(user: &Descriptor, namespace: &Descriptor) -> Result<bool, i32> {
    let owner = Descriptor::adopt(unsafe {
        syscall3(nr::IOCTL, namespace.raw() as usize, NS_GET_USERNS, 0)
    })?;
    let owner = filesystem::stat_fd(&owner, STATX_INO)?;
    let user = filesystem::stat_fd(user, STATX_INO)?;
    Ok(owner.device() == user.device() && owner.inode == user.inode)
}

fn mapped_user_namespace() -> Result<bool, i32> {
    let file = linux::open(c"/proc/self/uid_map", false)?;
    let mut bytes = [0; 96];
    let count = file.read(&mut bytes)?;
    let mut fields = bytes[..count]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|part| !part.is_empty());
    let parse = |value: Option<&[u8]>| {
        core::str::from_utf8(value.ok_or(EINVAL)?)
            .map_err(|_| EINVAL)?
            .parse::<u64>()
            .map_err(|_| EINVAL)
    };
    let inside = parse(fields.next())?;
    let outside = parse(fields.next())?;
    let count = parse(fields.next())?;
    Ok((inside, outside, count) != (0, 0, u64::from(u32::MAX)))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BootNetwork {
    pub(crate) enabled: bool,
    pub(crate) host_netns: Option<u64>,
}

impl BootNetwork {
    /// The caller supplies a live, terminated environment vector.
    pub(crate) unsafe fn from_envp(
        mut envp: *const *const core::ffi::c_char,
        explicit: bool,
    ) -> Self {
        let mut enabled = true;
        let mut container = false;
        let mut host_netns = None;
        while !unsafe { *envp }.is_null() {
            // SAFETY: the caller guarantees that every non-null slot is a C string.
            let bytes = unsafe { CStr::from_ptr(*envp) }.to_bytes();
            if let Some(value) = bytes.strip_prefix(b"container=") {
                container = value == b"systemd-nspawn";
            } else if let Some(value) = bytes.strip_prefix(b"LASPER_GUEST_NETWORK_IPV4=") {
                enabled = value == b"1";
            } else if let Some(value) = bytes.strip_prefix(b"LASPER_GUEST_HOST_NETNS=") {
                host_netns = core::str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|inode| *inode != 0);
            }
            envp = unsafe { envp.add(1) };
        }
        Self {
            enabled: (explicit || enabled) && container,
            host_netns,
        }
    }
}
