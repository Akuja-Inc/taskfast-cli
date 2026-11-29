# The state store trusts ownership and mode bits and does not read ACLs

The state walk (`state_store/safe_fs.rs`) refuses a directory or file that another user owns, and one that group or others can write. On macOS an ACL can grant another user write access while those mode bits look safe. The walk does not read ACLs.

To add an ACL entry to a directory, a user must own it or be root. The walk already refuses paths that another user owns, so the gap left is an ACL set by the owner, or one inherited from a parent folder. Reading an ACL on macOS needs `acl_get_fd_np`, which the `libc` crate does not bind, so it would take `unsafe` FFI (the crate denies `unsafe_code`) or an unverified xattr probe. Poll cannot defend against the owner's own ACLs or inherited ones without that.

So the CLI documents the limit instead: on macOS, do not keep state under a folder with ACLs that grant others write. Linux ACLs show in the group mode bits, so the mode check already covers them.

If a later change accepts contained `unsafe` for this, the check belongs in `safe_fs.rs` on the held directory and file descriptors.

Decided by the operator on cli#296 (round 6, F1).
