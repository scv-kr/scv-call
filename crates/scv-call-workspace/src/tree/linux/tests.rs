use super::{read_names, special_kind};
use crate::Error;
use nix::{
    dir::Dir,
    fcntl::OFlag,
    sys::stat::{Mode, SFlag},
};

#[test]
fn special_kind_uses_masked_ifmt_for_socket_and_block() {
    assert_eq!(special_kind(SFlag::S_IFIFO), "fifo");
    assert_eq!(special_kind(SFlag::S_IFSOCK), "socket");
    assert_eq!(special_kind(SFlag::S_IFCHR), "char");
    assert_eq!(special_kind(SFlag::S_IFBLK), "block");
    // Permissions mixed into st_mode must not confuse S_IFMT matching.
    let sock_with_perms = SFlag::from_bits_truncate(SFlag::S_IFSOCK.bits() | 0o755);
    let blk_with_perms = SFlag::from_bits_truncate(SFlag::S_IFBLK.bits() | 0o660);
    assert_eq!(sock_with_perms & SFlag::S_IFMT, SFlag::S_IFSOCK);
    assert_ne!(sock_with_perms & SFlag::S_IFMT, SFlag::S_IFDIR);
    assert_eq!(blk_with_perms & SFlag::S_IFMT, SFlag::S_IFBLK);
    assert_ne!(blk_with_perms & SFlag::S_IFMT, SFlag::S_IFDIR);
    assert_eq!(special_kind(sock_with_perms), "socket");
    assert_eq!(special_kind(blk_with_perms), "block");
}

#[test]
fn read_names_stops_at_remaining_limit() {
    let root = std::env::temp_dir().join(format!(
        "scv-call-workspace-read-names-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    for i in 0..5 {
        std::fs::File::create(root.join(format!("f{i}"))).unwrap();
    }
    let mut dir = Dir::open(
        &root,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    let err = read_names(&mut dir, 2, 2).unwrap_err();
    assert!(matches!(err, Error::SnapshotTooLarge(_)));
    assert_eq!(read_names(&mut dir, 5, 5).unwrap().len(), 5);
    std::fs::remove_dir_all(&root).unwrap();
}
