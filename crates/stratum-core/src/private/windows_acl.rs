//! Validate Windows index owners and DACLs against the process identity.
use windows_sys::Win32::{
    Security::{ACE_INHERITED_OBJECT_TYPE_PRESENT, ACE_OBJECT_TYPE_PRESENT},
    Storage::FileSystem::{FILE_READ_ATTRIBUTES, READ_CONTROL, SYNCHRONIZE},
    System::SystemServices::*,
};

// Binary SIDs for S-1-5-18 (Local System) and S-1-5-32-544 (BUILTIN\Administrators).
fn trusted(sid: &[u8], user: &[u8]) -> bool {
    const SYSTEM: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
    const ADMINS: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];
    sid == user || sid == SYSTEM || sid == ADMINS
}

// Decode the variable-length SID inside this ACE only. Object ACEs omit
// absent GUIDs and callbacks can append opaque application data after the SID.
fn private_ace(ace: &[u8], user: &[u8]) -> bool {
    let Some((&[kind, _, lo, hi, a, b, c, d], body)) = ace.split_first_chunk() else {
        return false;
    };
    if usize::from(u16::from_le_bytes([lo, hi])) != ace.len() {
        return false;
    }
    let trustee = match u32::from(kind) {
        ACCESS_DENIED_ACE_TYPE
        | ACCESS_DENIED_OBJECT_ACE_TYPE
        | ACCESS_DENIED_CALLBACK_ACE_TYPE
        | ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE => return true,
        ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => body,
        ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
            let Some((flags, rest)) = body.split_first_chunk() else {
                return false;
            };
            let flags = u32::from_le_bytes(*flags);
            if flags & !(ACE_OBJECT_TYPE_PRESENT | ACE_INHERITED_OBJECT_TYPE_PRESENT) != 0 {
                return false;
            }
            let Some(sid) = rest.get(16 * flags.count_ones() as usize..) else {
                return false;
            };
            sid
        }
        // Includes the reserved compound allow type and unknown layouts.
        _ => return false,
    };
    // Revision, subauthority count, six-byte authority, then one DWORD per RID.
    let [1, count @ 0..=15, ..] = *trustee else {
        return false;
    };
    let Some(sid) = trustee.get(..8 + 4 * usize::from(count)) else {
        return false;
    };
    // Only metadata queries and synchronization may be granted to other SIDs.
    let mask = u32::from_le_bytes([a, b, c, d]);
    mask & !(READ_CONTROL | FILE_READ_ATTRIBUTES | SYNCHRONIZE) == 0 || trusted(sid, user)
}

#[cfg(windows)]
fn process_user() -> anyhow::Result<Vec<u8>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Security::{
            GetLengthSid, GetTokenInformation, TokenUser, SECURITY_MAX_SID_SIZE, TOKEN_QUERY,
            TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    #[repr(C)]
    struct UserBuffer {
        info: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut buffer = UserBuffer {
        info: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut token = std::ptr::null_mut();
    let mut length = 0;
    // SAFETY: OpenProcessToken returns a new owned handle. On success the
    // TOKEN_USER points at its SID in the aligned buffer. Copy it before return.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::from_mut(&mut buffer).cast(),
            size_of::<UserBuffer>() as u32,
            &mut length,
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let sid = buffer.info.User.Sid;
        Ok(std::slice::from_raw_parts(sid.cast(), GetLengthSid(sid) as usize).to_vec())
    }
}

#[cfg(windows)]
pub(super) fn check_acl(file: &std::fs::File) -> anyhow::Result<()> {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut, slice::from_raw_parts};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            GetAce, GetLengthSid, IsValidAcl, IsValidSid, ACE_HEADER, DACL_SECURITY_INFORMATION,
            OWNER_SECURITY_INFORMATION,
        },
    };

    let user = process_user()?;
    let mut descriptor = null_mut();
    let mut owner = null_mut();
    let mut acl = null_mut();
    // SAFETY: the OS returns the owner and DACL inside descriptor. IsValidAcl
    // verifies the ACE bounds. Borrow each entry only until LocalFree.
    let private = unsafe {
        let error = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error as i32).into());
        }
        // The owner could otherwise grant itself access by rewriting the DACL.
        let private = !owner.is_null()
            && IsValidSid(owner) != 0
            && trusted(
                from_raw_parts(owner.cast(), GetLengthSid(owner) as usize),
                &user,
            )
            && !acl.is_null()
            && IsValidAcl(acl) != 0
            && (0..u32::from((*acl).AceCount)).all(|i| {
                let mut entry = null_mut();
                if GetAce(acl, i, &mut entry) == 0 {
                    return false;
                }
                let size = (*entry.cast::<ACE_HEADER>()).AceSize;
                private_ace(from_raw_parts(entry.cast(), usize::from(size)), &user)
            });
        LocalFree(descriptor);
        private
    };
    anyhow::ensure!(private, "Stratum index requires a private LocalAppData ACL");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{GENERIC_ALL, GENERIC_READ, GENERIC_WRITE},
        Storage::FileSystem::{
            DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_READ_DATA, FILE_WRITE_DATA,
            WRITE_DAC, WRITE_OWNER,
        },
    };

    fn nt_sid(rids: &[u32]) -> Vec<u8> {
        let mut bytes = vec![1, rids.len() as u8, 0, 0, 0, 0, 0, 5];
        bytes.extend(rids.iter().flat_map(|n| n.to_le_bytes()));
        bytes
    }

    fn ace(kind: u32, mask: u32, flags: u32, trustee: &[u8]) -> Vec<u8> {
        let mut bytes = vec![kind as u8, 0, 0, 0];
        bytes.extend(mask.to_le_bytes());
        if matches!(
            kind,
            ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE
        ) {
            bytes.extend(flags.to_le_bytes());
            for bit in [ACE_OBJECT_TYPE_PRESENT, ACE_INHERITED_OBJECT_TYPE_PRESENT] {
                if flags & bit != 0 {
                    // A GUID resembling a trusted SID must never authorize the trustee.
                    bytes.extend(nt_sid(&[32, 544]));
                }
            }
        }
        bytes.extend(trustee);
        if matches!(
            kind,
            ACCESS_ALLOWED_CALLBACK_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE
        ) {
            bytes.extend(nt_sid(&[18])); // opaque callback data
        }
        let len = bytes.len() as u16;
        bytes[2..4].copy_from_slice(&len.to_le_bytes());
        bytes
    }

    #[test]
    fn all_allow_layouts_use_the_exact_trustee_sid() {
        let user = nt_sid(&[21, 11, 22, 33, 1001]);
        let other_user = nt_sid(&[21, 11, 22, 33, 1002]);
        let network = nt_sid(&[2]);
        let other_group = nt_sid(&[32, 545]);
        let system = nt_sid(&[18]);
        let admins = nt_sid(&[32, 544]);
        for kind in [
            ACCESS_ALLOWED_ACE_TYPE,
            ACCESS_ALLOWED_CALLBACK_ACE_TYPE,
            ACCESS_ALLOWED_OBJECT_ACE_TYPE,
            ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE,
        ] {
            for flags in 0..=3 {
                for sid in [&user, &system, &admins] {
                    assert!(private_ace(&ace(kind, GENERIC_ALL, flags, sid), &user));
                }
                for sid in [&other_user, &network, &other_group] {
                    for mask in [
                        GENERIC_READ,
                        GENERIC_WRITE,
                        GENERIC_ALL,
                        FILE_READ_DATA,
                        FILE_WRITE_DATA,
                        FILE_APPEND_DATA,
                        FILE_DELETE_CHILD,
                        DELETE,
                        WRITE_DAC,
                        WRITE_OWNER,
                    ] {
                        assert!(
                            !private_ace(&ace(kind, mask, flags, sid), &user),
                            "kind={kind}, flags={flags}, mask={mask}"
                        );
                    }
                    assert!(private_ace(
                        &ace(
                            kind,
                            READ_CONTROL | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                            flags,
                            sid
                        ),
                        &user
                    ));
                }
            }
        }
    }

    #[test]
    fn rejects_uncertain_grants_and_distinguishes_denials() {
        let user = nt_sid(&[21, 11, 22, 33, 1001]);
        let network = nt_sid(&[2]);
        for kind in [ACCESS_ALLOWED_COMPOUND_ACE_TYPE, 0xff] {
            assert!(!private_ace(&ace(kind, GENERIC_READ, 0, &user), &user));
        }
        assert!(private_ace(
            &ace(ACCESS_DENIED_ACE_TYPE, GENERIC_ALL, 0, &network),
            &user
        ));
        assert!(!private_ace(
            &ace(ACCESS_ALLOWED_OBJECT_ACE_TYPE, GENERIC_ALL, 4, &user),
            &user
        ));
        let mut truncated = ace(ACCESS_ALLOWED_OBJECT_ACE_TYPE, GENERIC_READ, 3, &user);
        while !truncated.is_empty() {
            truncated.pop();
            let size = truncated.len() as u16;
            if let Some(field) = truncated.get_mut(2..4) {
                field.copy_from_slice(&size.to_le_bytes());
            }
            assert!(!private_ace(&truncated, &user));
        }
    }
}
