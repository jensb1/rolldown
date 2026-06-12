//! Bare-engine regression test for the atomic-rename watch-death bug
//! (jensb1/rolldown#1, tracked in #2).
//!
//! A per-FILE inotify/kqueue watch follows the inode, so an atomic-rename writer
//! (write temp file → `rename()` over the target — TanStack Router's
//! `routeTree.gen.ts`, editor atomic saves, most codegen) replaces the inode and
//! silently orphans the watch: it never fires again for that path. The fix
//! watches the parent DIRECTORY instead, which survives child renames.
//!
//! This MUST use the native recommended watcher (no polling): `PollWatcher`
//! stats by path and so never exhibited the bug. Native FS events are
//! timing-sensitive, so the test is `#[ignore]`d to keep CI deterministic; run
//! it explicitly with `cargo test -p rolldown_dev -- --ignored`.

use std::{
  sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  },
  time::Duration,
};

use rolldown::{BundlerOptions, ExperimentalOptions};
use rolldown_dev::{BundlerConfig, DevEngine, DevOptions};

/// Poll `count` until it reaches `target`, or give up after ~10s.
async fn wait_until(count: &AtomicUsize, target: usize) -> bool {
  for _ in 0..100 {
    if count.load(Ordering::SeqCst) >= target {
      return true;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses the native fs watcher; timing-sensitive, run manually with --ignored"]
async fn atomic_rename_keeps_file_watch_alive() {
  // Canonicalize so the cwd matches the absolute paths the native watcher
  // reports (on macOS `std::env::temp_dir()` lives under the `/var -> /private/var`
  // symlink, but FSEvents reports the resolved `/private/var` path).
  let base = std::env::temp_dir().join(format!("rolldown-dev-atomic-rename-{}", std::process::id()));
  std::fs::create_dir_all(&base).unwrap();
  let dir = std::fs::canonicalize(&base).unwrap();

  let main_js = dir.join("main.js");
  let dep_js = dir.join("dep.js");
  std::fs::write(&main_js, "import './dep.js'\nconsole.log(1)").unwrap();
  std::fs::write(&dep_js, "export const dep = 1").unwrap();

  // Count HMR callbacks that carry at least one changed file (the initial full
  // build does not invoke this callback, so the count starts at 0).
  let hmr_count = Arc::new(AtomicUsize::new(0));
  let hmr_count_cb = Arc::clone(&hmr_count);

  let config = BundlerConfig::new(
    BundlerOptions {
      input: Some(vec!["./main.js".to_string().into()]),
      cwd: Some(dir.clone()),
      experimental: Some(ExperimentalOptions {
        incremental_build: Some(true),
        ..Default::default()
      }),
      ..Default::default()
    },
    vec![],
  );

  let engine = DevEngine::new(
    config,
    DevOptions {
      // Default (auto) rebuild strategy → `TaskInput::Hmr`, which runs
      // `generate_hmr_updates` and invokes `on_hmr_updates`.
      on_hmr_updates: Some(Arc::new(move |result| {
        if let Ok((_updates, changed_files)) = result {
          if !changed_files.is_empty() {
            hmr_count_cb.fetch_add(1, Ordering::SeqCst);
          }
        }
      })),
      ..Default::default()
    },
  )
  .unwrap();

  engine.run().await.unwrap();

  // Let the watcher settle after the initial build registers its watches.
  tokio::time::sleep(Duration::from_millis(300)).await;

  // 1. Atomic-rename write to dep.js. On a per-file watch this orphans the watch
  //    (the inode is replaced) and no HMR event ever fires.
  let tmp = dir.join("dep.js.tmp");
  std::fs::write(&tmp, "export const dep = 2").unwrap();
  std::fs::rename(&tmp, &dep_js).unwrap();
  assert!(
    wait_until(&hmr_count, 1).await,
    "atomic-rename write to a watched file should trigger an HMR update",
  );

  // 2. The discriminator from issue #1: after the first rename, even an in-place
  //    edit to the same path produced no event on the buggy watch. With
  //    directory watching the watch survives and this fires.
  std::fs::write(&dep_js, "export const dep = 3").unwrap();
  assert!(
    wait_until(&hmr_count, 2).await,
    "a subsequent edit must still fire — proves the watch survived the rename",
  );

  engine.close().await.unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}
