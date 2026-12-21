#![cfg(test)]
#![allow(dead_code)]

// Load the same std-only production guards used by worktree_session.rs. The
// isolated suite needs no Cargo package, network, credentials, or real repo.
// Run from the repository root with:
//   rustc --edition=2024 --test tests/worktree-session/harness.rs -o E:\claudex\test\worktree-session-tests.exe
//   E:\claudex\test\worktree-session-tests.exe
#[path = "../../rust/worktree_git.rs"]
mod worktree_git;
#[path = "../../rust/tools/worktree_safety.rs"]
mod worktree_safety;
