//! The front listener as a socket of the machine (Unix). Whoever can open the socket is the entry in
//! front: the core takes the caller's address from its `X-Forwarded-For` (S2 section 2, step 9), and the
//! flood limits and the app's `X-Forwarded-For` follow it. So nobody else may open it: the socket lies in a
//! folder of the program's own user that others can neither enter nor write, and the socket itself is for
//! that user and its group.

use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use tokio::net::UnixListener;

use super::ServeError;

/// The most the folder of the socket may allow: everything for its user, reading and entering for its
/// group, nothing for others. A folder that allows more is refused, and the program does not start.
pub const SOCKET_FOLDER_MOST: u32 = 0o750;

/// The socket's own mode, set right after it is bound: its user and its group may connect.
pub const SOCKET_MODE: u32 = 0o660;

/// Binds the socket at `path` after the checks above. An old socket at the path is replaced; anything else
/// there stays, and the program does not start.
pub(crate) fn bind(path: &Path) -> Result<UnixListener, ServeError> {
    let refused = |why: String| Err(ServeError::Unsafe(why));
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let link = std::fs::symlink_metadata(folder)?;
    if link.file_type().is_symlink() {
        return refused(format!(
            "{} is a link; name the folder itself",
            folder.display()
        ));
    }
    if !link.is_dir() {
        return refused(format!("{} is no folder", folder.display()));
    }
    let user = nix::unistd::geteuid().as_raw();
    if link.uid() != user {
        return refused(format!(
            "{} belongs to user {}, not to this program's user {user}",
            folder.display(),
            link.uid()
        ));
    }
    let mode = link.mode() & 0o777;
    if mode & !SOCKET_FOLDER_MOST != 0 {
        return refused(format!(
            "{} allows {mode:o}; at most {SOCKET_FOLDER_MOST:o}, so that nobody else can reach the socket",
            folder.display()
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return refused(format!("{} is there and is no socket", path.display()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A new folder with this mode.
    fn folder(mode: u32) -> PathBuf {
        let folder = std::env::temp_dir().join(format!(
            "ever-gateway-socket-{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ));
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        folder
    }

    #[tokio::test]
    async fn a_folder_that_others_may_enter_or_write_is_refused() {
        for mode in [0o755, 0o751, 0o770, 0o777] {
            let folder = folder(mode);
            let bound = bind(&folder.join("front.sock"));
            assert!(
                matches!(bound, Err(ServeError::Unsafe(_))),
                "{mode:o}: {bound:?}"
            );
            assert!(
                !folder.join("front.sock").exists(),
                "{mode:o}: nothing was bound"
            );
        }
        for mode in [0o750, 0o700] {
            let folder = folder(mode);
            assert!(bind(&folder.join("front.sock")).is_ok(), "{mode:o}");
        }
    }

    #[tokio::test]
    async fn the_socket_is_for_its_user_and_group_alone() {
        let path = folder(0o750).join("front.sock");
        let _listener = bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, SOCKET_MODE, "{mode:o}");
    }

    #[tokio::test]
    async fn only_an_old_socket_at_the_path_is_replaced() {
        let folder = folder(0o750);
        let file = folder.join("notes.txt");
        std::fs::write(&file, "kept").unwrap();
        let bound = bind(&file);
        assert!(matches!(bound, Err(ServeError::Unsafe(_))), "{bound:?}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "kept",
            "a file is never removed"
        );

        let old = folder.join("front.sock");
        drop(std::os::unix::net::UnixListener::bind(&old).unwrap());
        assert!(old.exists(), "a socket of an earlier start stays behind");
        assert!(bind(&old).is_ok(), "an old socket is replaced");
    }
}
