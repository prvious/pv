use camino::{Utf8Path, Utf8PathBuf};

use crate::fs;

/// The folder whose hook approvals cover a Project at `path`: the same folder in the
/// repository's main checkout, wherever a registered linked worktree lives on disk. Anything PV
/// can't confirm, such as a submodule, a bare repository's worktree or an unreadable entry, keeps
/// `path`, so PV asks again instead of borrowing another folder's approvals.
pub fn hook_approval_folder(path: &Utf8Path) -> Utf8PathBuf {
    linked_worktree_main_folder(path).unwrap_or_else(|| path.to_owned())
}

/// The linked worktree checkout holding `path`, and the Git entry directory its `.git` file names.
pub fn linked_worktree(path: &Utf8Path) -> Option<(&Utf8Path, Utf8PathBuf)> {
    let checkout = path
        .ancestors()
        .find(|ancestor| fs::path_entry_exists(&ancestor.join(".git")).unwrap_or(false))?;
    // A main checkout's `.git` is a directory, which reads as an error here.
    let gitdir = fs::read_to_string(&checkout.join(".git")).ok()?;
    let entry_dir = fs::normalize(&checkout.join(gitdir.trim().strip_prefix("gitdir:")?.trim()));
    Some((checkout, entry_dir))
}

fn linked_worktree_main_folder(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let (checkout, entry_dir) = linked_worktree(path)?;
    // Git's entry names the checkout it registered. Comparing checkout folders, not `.git` files,
    // rejects a hand-made `.git` file and a `.git` symlinked to a registered worktree's.
    let registered = fs::read_to_string(&entry_dir.join("gitdir")).ok()?;
    let registered_git = fs::normalize(&entry_dir.join(registered.trim()));
    if fs::canonicalize(registered_git.parent()?).ok()? != fs::canonicalize(checkout).ok()? {
        return None;
    }
    let common_dir = fs::read_to_string(&entry_dir.join("commondir")).ok()?;
    let common_dir = fs::canonicalize(&fs::normalize(&entry_dir.join(common_dir.trim()))).ok()?;
    // A bare repository has no main checkout.
    if common_dir.file_name() != Some(".git") {
        return None;
    }
    // Git keeps the entry inside that repository; a folder elsewhere could name any repository.
    if fs::canonicalize(&entry_dir).ok()?.parent() != Some(common_dir.join("worktrees").as_path()) {
        return None;
    }

    let folder = common_dir.parent()?.join(path.strip_prefix(checkout).ok()?);
    // Joining an empty path adds a trailing slash, and approvals match the folder's exact text.
    Some(fs::normalize(&folder))
}
