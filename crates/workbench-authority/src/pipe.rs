//! Resolve the kernel token of the peer that wrote the hello. Never dispatch
//! work or cross an await point with a client token on a runtime thread.
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::GetLastError,
    Security::*,
    System::{Pipes::ImpersonateNamedPipeClient, Threading::*},
};

/// Why this end refused its peer. The peer's SID is never named.
fn refused(reason: std::fmt::Arguments<'_>) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("pipe peer refused: {reason}"),
    )
}

fn sid(token: OwnedHandle) -> io::Result<Vec<u8>> {
    let mut size = 0;
    // SAFETY: null buffer queries the required length.
    unsafe {
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
    }
    if size < size_of::<TOKEN_USER>() as u32 {
        return Err(io::Error::last_os_error());
    }
    let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: aligned storage of the requested length. The returned user SID
    // points into this storage and is copied before that storage is dropped.
    unsafe {
        let info = data.as_mut_ptr().cast::<TOKEN_USER>();
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            info.cast(),
            size,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let id = (*info).User.Sid;
        Ok(std::slice::from_raw_parts(id.cast(), GetLengthSid(id) as usize).to_vec())
    }
}

pub(super) fn verified_user(
    stream: &tokio::net::windows::named_pipe::NamedPipeServer,
) -> io::Result<String> {
    let mut ours = null_mut();
    let mut peer = null_mut();
    // SAFETY: all handles are live. Only these non-panicking OS calls run
    // while impersonating. A failed revert must never return to the executor.
    let (ours, peer) = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut ours) == 0 {
            return Err(io::Error::last_os_error());
        }
        let ours = OwnedHandle::from_raw_handle(ours);
        if ImpersonateNamedPipeClient(stream.as_raw_handle()) == 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!("cannot impersonate the pipe client: {error}"),
            ));
        }
        let ok = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut peer);
        // Read before the revert, which may overwrite it. Formatted only after.
        let code = if ok == 0 { GetLastError() } else { 0 };
        if RevertToSelf() == 0 {
            std::process::abort();
        }
        if ok == 0 {
            return Err(refused(format_args!(
                "cannot open the client token (os error {code})"
            )));
        }
        (ours, OwnedHandle::from_raw_handle(peer))
    };
    let local = sid(ours)?;
    if sid(peer)? != local {
        return Err(refused(format_args!("the client runs as another user")));
    }
    Ok(local.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use crate::verify_unix_peer;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::windows::named_pipe::{
            ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
        },
    };
    use windows_sys::Win32::Storage::FileSystem::{SECURITY_ANONYMOUS, SECURITY_IDENTIFICATION};

    async fn pair(quality_of_service: u32) -> (NamedPipeServer, NamedPipeClient) {
        let name = format!(r"\\.\pipe\evorch-authority-test-{}", uuid::Uuid::new_v4());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let client = ClientOptions::new()
            .security_qos_flags(quality_of_service)
            .open(&name)
            .unwrap();
        server.connect().await.unwrap();
        (server, client)
    }

    // Round 2 of the spike asserted here that the check fails before the first read. It does not:
    // Windows Server 2025 verified the peer at once. The order is the caller's duty alone.
    #[tokio::test]
    async fn the_same_user_is_verified_after_its_first_bytes_were_read() {
        let (mut server, mut client) = pair(SECURITY_IDENTIFICATION).await;
        client.write_u8(7).await.unwrap();
        assert_eq!(server.read_u8().await.unwrap(), 7);
        verify_unix_peer(&server).unwrap();
    }

    #[tokio::test]
    async fn a_client_that_hides_its_identity_is_refused() {
        let (mut server, mut client) = pair(SECURITY_ANONYMOUS).await;
        client.write_u8(7).await.unwrap();
        assert_eq!(server.read_u8().await.unwrap(), 7);
        assert!(verify_unix_peer(&server).is_err());
    }
}
