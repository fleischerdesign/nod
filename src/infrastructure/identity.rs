//! Process and peer identity resolution via libc (P1).
//!
//! The domain `Actor` is pure; this adapter is the only place that reads the
//! operating system's user and group databases.

use crate::domain::actor::Actor;

/// Resolves the identity of the current process.
pub fn current_actor() -> Actor {
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        let mut actor = actor_for_uid(uid);
        let mut groups = process_group_names();
        let primary = primary_group_name(uid);
        if let Some(primary) = primary {
            if !groups.iter().any(|name| name == &primary) {
                groups.push(primary);
            }
        }
        if !groups.is_empty() {
            actor.groups = groups;
        }
        actor
    }
    #[cfg(not(unix))]
    {
        Actor::unknown()
    }
}

/// Resolves an actor for a numeric uid (used for control-socket peers).
pub fn actor_for_uid(uid: u32) -> Actor {
    #[cfg(unix)]
    {
        match passwd_for_uid(uid) {
            Some((user, primary_gid)) => {
                let mut groups = Vec::new();
                if let Some(primary) = group_name(primary_gid) {
                    groups.push(primary);
                }
                for gid in groups_for_user(&user, primary_gid) {
                    if let Some(name) = group_name(gid) {
                        if !groups.iter().any(|existing| existing == &name) {
                            groups.push(name);
                        }
                    }
                }
                Actor { uid, user, groups }
            }
            None => Actor {
                uid,
                user: uid.to_string(),
                groups: Vec::new(),
            },
        }
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
        Actor::unknown()
    }
}

#[cfg(unix)]
fn passwd_for_uid(uid: u32) -> Option<(String, libc::gid_t)> {
    use std::ffi::CStr;

    let mut pwd = unsafe { std::mem::zeroed::<libc::passwd>() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    for capacity in [16 * 1024usize, 64 * 1024, 256 * 1024] {
        let mut buffer = vec![0u8; capacity];
        let status = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &mut pwd,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == 0 && !result.is_null() && !pwd.pw_name.is_null() {
            let name = unsafe { CStr::from_ptr(pwd.pw_name) }
                .to_string_lossy()
                .into_owned();
            return Some((name, pwd.pw_gid));
        }
        if status != libc::ERANGE {
            break;
        }
    }
    None
}

#[cfg(unix)]
fn primary_group_name(uid: u32) -> Option<String> {
    passwd_for_uid(uid).and_then(|(_, gid)| group_name(gid))
}

#[cfg(unix)]
fn group_name(gid: libc::gid_t) -> Option<String> {
    use std::ffi::CStr;

    let mut grp = unsafe { std::mem::zeroed::<libc::group>() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    for capacity in [8 * 1024usize, 32 * 1024, 128 * 1024] {
        let mut buffer = vec![0u8; capacity];
        let status = unsafe {
            libc::getgrgid_r(
                gid,
                &mut grp,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == 0 && !result.is_null() && !grp.gr_name.is_null() {
            return Some(
                unsafe { CStr::from_ptr(grp.gr_name) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        if status != libc::ERANGE {
            break;
        }
    }
    None
}

#[cfg(unix)]
fn process_group_names() -> Vec<String> {
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count <= 0 {
        return Vec::new();
    }
    let mut gids = vec![0 as libc::gid_t; count as usize];
    let filled = unsafe { libc::getgroups(count, gids.as_mut_ptr()) };
    if filled < 0 {
        return Vec::new();
    }
    gids.truncate(filled as usize);
    let mut names = Vec::new();
    for gid in gids {
        if let Some(name) = group_name(gid) {
            if !names.iter().any(|existing| existing == &name) {
                names.push(name);
            }
        }
    }
    names
}

#[cfg(unix)]
fn groups_for_user(user: &str, primary_gid: libc::gid_t) -> Vec<libc::gid_t> {
    use std::ffi::CString;

    let Ok(c_user) = CString::new(user) else {
        return Vec::new();
    };
    let mut count: libc::c_int = 16;
    let mut groups = vec![0 as libc::gid_t; count as usize];
    let status = unsafe {
        libc::getgrouplist(
            c_user.as_ptr(),
            primary_gid,
            groups.as_mut_ptr(),
            &mut count,
        )
    };
    if status < 0 {
        if count <= 0 {
            return Vec::new();
        }
        groups.resize(count as usize, 0);
        let status = unsafe {
            libc::getgrouplist(
                c_user.as_ptr(),
                primary_gid,
                groups.as_mut_ptr(),
                &mut count,
            )
        };
        if status < 0 {
            return Vec::new();
        }
    }
    groups.truncate(count.max(0) as usize);
    groups
}

/// Resolves the actor of a control-socket peer from its UID.
pub fn peer_actor(peer_uid: Option<u32>) -> Option<Actor> {
    peer_uid.map(actor_for_uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_actor_has_a_non_empty_user_name() {
        let actor = current_actor();
        assert!(!actor.user.is_empty());
        assert_ne!(actor.user, "unknown");
    }

    #[test]
    fn actor_for_uid_matches_the_current_process_uid() {
        #[cfg(unix)]
        {
            let uid = unsafe { libc::geteuid() };
            let actor = actor_for_uid(uid);
            assert_eq!(actor.uid, uid);
            assert!(!actor.user.is_empty());
        }
    }

    #[test]
    fn unknown_uid_falls_back_to_a_numeric_name() {
        let actor = actor_for_uid(4_000_000_000);
        assert_eq!(actor.uid, 4_000_000_000);
        assert_eq!(actor.user, "4000000000");
    }

    #[test]
    fn peer_actor_handles_absence() {
        assert_eq!(peer_actor(None), None);
    }
}
