use crate::config::GlobalConfig;
use crate::fs;
use crate::fs::MoveStrategy;
use crate::{Rootset, Tracer, Volumes};
use crate::{SyncJob, SyncJobMeta, SyncJobs};
use anyhow::{anyhow, bail, Result};
use notify::{Event, EventKind};
use std::collections::{HashMap, HashSet};
use std::fs::canonicalize;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// A syncjob task that is running.
struct Running {
    /// Folder the syncjob moves files out of
    src: PathBuf,
    /// Wakes the syncjob up. Dropping it closes the channel and ends the task.
    trigger: mpsc::Sender<()>,
}

/// Running syncjobs, indexed by their identity.
type RunningSyncJobs = HashMap<SyncJobMeta, Running>;

/// Start a syncjob task and keep its trigger in `running`.
///
/// The task syncs the slide once and then again every time it is triggered.
/// It ends when its trigger is dropped.
async fn register_syncjob(
    tracer: &Tracer,
    command_tx: &mpsc::Sender<String>,
    move_req: MoveStrategy,
    dry_run: bool,
    mut syncjob: SyncJob,
    running: &mut RunningSyncJobs,
) -> Result<()> {
    log::debug!("Syncing {:?}", syncjob);
    let trace = tracer.annotate_author(format!("{syncjob:?}"));
    let Some(trigger) = syncjob.take_trigger() else {
        bail!("No trigger found for sync job {syncjob:?}");
    };
    running.insert(
        syncjob.meta.clone(),
        Running {
            src: syncjob.src.clone(),
            trigger,
        },
    );

    command_tx
        .send(format!("watchr {}", syncjob.src.display()))
        .await?;

    // Spawn a new tokio async task for this syncjob
    // Drop the JoinHandle. The async task is now free to die when it finishes its job

    // Syncjob loop
    // FIXME: Retrieve the handle to control its lifetime and ensure it is properly shutdown (see https://github.com/debuti/bitslides/pull/5#discussion_r3299838669)
    tokio::spawn(async move {
        loop {
            if let Err(e) = sync_slide(&syncjob, dry_run, &trace, &move_req).await {
                bail!(
                    "Error syncing {:?} -> {:?}: {:?}",
                    syncjob.src,
                    syncjob.dst,
                    e
                );
            }
            // FIXME: Maybe use tokio::sync::notify here instead!
            // None is received when the mpsc::Sender is dropped
            if syncjob.borrow_receiver().recv().await.is_none() {
                return Ok(());
            }
        }
    });

    Ok(())
}

/// Core task creation
///
/// The core receives events and, if needed, triggers commands. It also
/// starts and stops the syncjob tasks so they match the volumes present.
///
pub(crate) fn core(
    tracer: &Tracer,
    mut event_rx: mpsc::Receiver<Event>,
    command_tx: mpsc::Sender<String>,
    config: GlobalConfig,
) {
    let move_req = MoveStrategy {
        collision: config.collision,
        safe: config.safe,
        check: config.check,
        retries: config.retries,
    };

    let tracer = tracer.annotate_author("Core".to_string());

    // FIXME: Retrieve the handle to control its lifetime and ensure it is properly shutdown (see https://github.com/debuti/bitslides/pull/5#discussion_r3299838669)
    tokio::spawn(async move {
        let rootsets = config.rootsets;
        let mut volumes = Volumes::new();
        let mut running = RunningSyncJobs::new();

        reconcile(
            &tracer,
            &command_tx,
            &move_req,
            config.dry_run,
            &rootsets,
            &mut volumes,
            &mut running,
        )
        .await?;

        // Core main loop. Exits if the event_tx drops
        'event_loop: while let Some(event) = event_rx.recv().await {
            match event.kind {
                EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) => {
                    // Match both the raw paths and their canonical form: the roots may be
                    // given through symlinks, so only the canonical path matches them, while
                    // removed paths can't be canonicalized (they no longer exist), so only
                    // the raw path is left. Extending keeps both.
                    let mut event_paths = event.paths.clone();
                    event_paths.extend(event.paths.iter().flat_map(canonicalize));

                    // A volume or a slide appeared or disappeared: bring the syncjobs up to date
                    if event_paths
                        .iter()
                        .any(|path| is_structural(&rootsets, &volumes, path))
                    {
                        let _ = tracer
                            .async_log("Event", &format!("structural change {:?}", event.paths))
                            .await;
                        if let Err(e) = reconcile(
                            &tracer,
                            &command_tx,
                            &move_req,
                            config.dry_run,
                            &rootsets,
                            &mut volumes,
                            &mut running,
                        )
                        .await
                        {
                            log::error!("Reconcile failed: {e:?}");
                        }
                    }

                    // FIXME: Move the following block to its own fn
                    // See if the path is a syncjob (New/Changed/Removed data)
                    for Running { src, trigger } in running.values() {
                        // Check if any event path is within the watched directory
                        for event_path in &event_paths {
                            if event_path.starts_with(src) {
                                let _ = tracer
                                    .async_log(
                                        "Event",
                                        &format!("launching {}", event_path.display()),
                                    )
                                    .await;
                                if trigger.capacity() > 0 {
                                    let _ = trigger.send(()).await;
                                    continue 'event_loop;
                                }
                                let _ = tracer.async_log("Event", "skipped!").await;
                                continue 'event_loop;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Ok::<(), anyhow::Error>(())
    });
}

/// Bring the running syncjobs in line with the volumes currently present.
///
/// Rescans the rootsets, starts the syncjobs that are missing and stops the
/// ones that are no longer wanted (dropping their trigger ends their task).
async fn reconcile(
    tracer: &Tracer,
    command_tx: &mpsc::Sender<String>,
    move_req: &MoveStrategy,
    dry_run: bool,
    rootsets: &[Rootset],
    volumes: &mut Volumes,
    running: &mut RunningSyncJobs,
) -> Result<()> {
    *volumes = volume_discovery(rootsets);
    let desired = build_syncjobs(volumes)?;

    let running_metas: HashSet<&SyncJobMeta> = running.keys().collect();
    let desired_metas: HashSet<&SyncJobMeta> = (&desired).into_iter().map(|s| &s.meta).collect();
    let (to_start, to_stop) = plan(&running_metas, &desired_metas);
    // Only the deltas (usually few or none) are cloned, to release the
    // borrows on `running` and `desired` before mutating/consuming them.
    let to_start: HashSet<SyncJobMeta> = to_start.into_iter().cloned().collect();
    let to_stop: Vec<SyncJobMeta> = to_stop.into_iter().cloned().collect();

    for meta in to_stop {
        log::info!("Stopping syncjob {meta:?}");
        running.remove(&meta);
    }

    for syncjob in desired {
        if to_start.contains(&syncjob.meta) {
            register_syncjob(
                tracer,
                command_tx,
                move_req.clone(),
                dry_run,
                syncjob,
                running,
            )
            .await?;
        }
    }

    log::debug!("Running syncjobs: {:#?}", running.keys());
    Ok(())
}

/// Decide which syncjobs to start and which to stop.
///
/// Returns `(to_start, to_stop)`. Works on references, so nothing is cloned.
fn plan<'a>(
    running: &HashSet<&'a SyncJobMeta>,
    desired: &HashSet<&'a SyncJobMeta>,
) -> (HashSet<&'a SyncJobMeta>, HashSet<&'a SyncJobMeta>) {
    let to_start = desired.difference(running).copied().collect();
    let to_stop = running.difference(desired).copied().collect();
    (to_start, to_stop)
}

/// Whether a change in `path` may add or remove volumes or slides.
///
/// That is: a root itself, a direct child of a root (a volume), or a direct
/// child of a volume's slides folder (a slide). It doesn't look at the disk,
/// so it also works for paths that no longer exist.
fn is_structural(rootsets: &[Rootset], volumes: &Volumes, path: &Path) -> bool {
    // A root itself, or a folder right inside one (a volume)
    let in_roots = rootsets
        .iter()
        .flat_map(|rootset| &rootset.roots)
        .any(|root| root == path || is_direct_child_folder(root, path));

    // ...or a folder right inside a volume's slides folder (a slide)
    in_roots
        || volumes
            .into_iter()
            .any(|volume| is_direct_child_folder(&volume.slides_path(), path))
}

fn is_direct_child_folder(root: &Path, event_path: &Path) -> bool {
    if let Ok(relative_path) = event_path.strip_prefix(root) {
        let mut components = relative_path.components();

        match (components.next(), components.next()) {
            // Exactly one component exists
            (Some(_), None) => true,
            _ => false,
        }
    } else {
        false
    }
}

/// Discover volumes in the rootsets
fn volume_discovery(rootsets: &[Rootset]) -> Volumes {
    let mut result = Volumes::new();

    // Analyze each rootset to extract volumes and slides
    for rootset in rootsets {
        let some_volumes = rootset.into_volumes();
        result.extend(some_volumes);
    }

    log::debug!("Volumes for all configs: {result:#?}");
    result
}

/// Compose the sync jobs from the volume information.
///
/// This function will create the sync jobs based on the identified slides.
///
fn build_syncjobs(volumes: &mut Volumes) -> Result<SyncJobs> {
    let mut syncjobmetas = Vec::new();

    for src_name in volumes.names() {
        // Skip disabled volumes
        if volumes[src_name].disabled {
            continue;
        }

        for slide in &volumes[src_name].slides {
            let dst_name = &slide.name;

            if src_name == dst_name {
                continue;
            }
            log::debug!("Evaluating routes from {src_name} to {dst_name}");

            // If the destination volume is available, its a direct slide
            if volumes.contains_name(dst_name) && !volumes[dst_name].disabled {
                syncjobmetas.push(SyncJobMeta::new(src_name, dst_name, dst_name));
                log::debug!(" + Added direct route from {src_name} to {dst_name}");
                continue;
            }

            match &slide.or_else {
                // If the slide has a default route, and the default route is available, its a indirect slide
                Some(def_route_name) => {
                    if volumes.contains_name(def_route_name) && !volumes[def_route_name].disabled {
                        syncjobmetas.push(SyncJobMeta::new(src_name, def_route_name, dst_name));
                        log::debug!(" + Added indirect route from {src_name} to {dst_name} via {def_route_name}");
                        continue;
                    }
                    log::info!(
                        "\"{dst_name}\" and default route \"{def_route_name}\" not available"
                    );
                }
                _ => {
                    log::info!("\"{dst_name}\" not available and no default route");
                }
            }
        }
    }

    // Create the slides that are missing in the destination volumes
    for syncjobmeta in &syncjobmetas {
        if !volumes[&syncjobmeta.via]
            .slides
            .contains_name(&syncjobmeta.dst)
        {
            volumes
                .get_mut(&syncjobmeta.via)
                .ok_or_else(|| anyhow!("Volume not found"))?
                .create_slide(&syncjobmeta.dst)?;
        }
    }

    let mut syncjobs = SyncJobs::new();
    for syncjobmeta in syncjobmetas {
        syncjobs.insert(syncjobmeta.activate(volumes)?);
    }
    Ok(syncjobs)
}

/// Sync the contents of a slide.
///
async fn sync_slide(
    syncjob: &SyncJob,
    dry_run: bool,
    tracer: &Tracer,
    move_req: &MoveStrategy,
) -> Result<()> {
    log::info!("Syncing {:?}", syncjob);

    let entries = syncjob.src.read_dir();
    if entries.is_err() {
        bail!("{:?} cannot be read", syncjob.src);
    }

    // Sync every folder inside the slide
    for entry in entries?.flatten() {
        let entry_path = entry.path();
        let file_type = entry.file_type();
        if let Ok(file_type) = file_type {
            // The slide should only contain directories or config files
            if !file_type.is_dir() {
                log::warn!("{} is not a directory", entry_path.display());
                continue;
            }
            let dst = syncjob.dst.join(entry.file_name());
            fs::sync(&entry_path, &dst, dry_run, tracer, move_req).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;
    pub(crate) use crate::tests::setup;
    use crate::Rootset;

    /// Test the building of sync jobs between volumes
    #[test]
    fn test_build_syncjobs() {
        // Prerequisite: Setup the test context
        let ctx = setup().unwrap();

        // Prerequisite: Identify the volumes in the root folders
        let mut volumes = {
            let rootset_config = Rootset {
                keyword: "slides".into(),
                roots: ctx.roots,
            };
            rootset_config.into_volumes()
        };

        // Action: Call build_syncjobs operation with the identified volumes
        let syncjobs = build_syncjobs(&mut volumes).unwrap();

        #[cfg(false)]
        {
            println!("Syncjobs:");
            for syncjob in &syncjobs {
                println!("  {:?}", syncjob);
            }
        }

        #[rustfmt::skip]
        let expected_syncjobs =[
            SyncJobMeta::new("foo", "bar", "bar").activate(&volumes).unwrap(),
            SyncJobMeta::new("foo", "baz", "baz").activate(&volumes).unwrap(),
            SyncJobMeta::new("bar", "foo", "foo").activate(&volumes).unwrap(),
            SyncJobMeta::new("bar", "baz", "baz").activate(&volumes).unwrap(),
            SyncJobMeta::new("baz", "foo", "foo").activate(&volumes).unwrap(),
            SyncJobMeta::new("baz", "bar", "bar").activate(&volumes).unwrap(),
            SyncJobMeta::new("els", "foo", "foo").activate(&volumes).unwrap(),
            SyncJobMeta::new("els", "bar", "bar").activate(&volumes).unwrap(),
            SyncJobMeta::new("els", "baz", "baz").activate(&volumes).unwrap(),
            // Indirect syncjobs
            SyncJobMeta::new("baz", "bar", "qux_").activate(&volumes).unwrap(),
        ];

        // Check: The result should match the length and content of the expected sync jobs
        assert_eq!(syncjobs.len(), expected_syncjobs.len());
        for expected_syncjob in expected_syncjobs {
            assert!(
                syncjobs.contains(&expected_syncjob),
                "Missing {:?}",
                expected_syncjob
            );
        }

        // Check: The sync jobs don't contain disabled volumes
        assert!(!syncjobs.contains(
            &SyncJobMeta::new("disabled", "foo", "foo")
                .activate(&volumes)
                .unwrap()
        ));
    }

    /// Test that reconcile's plan starts what is missing and stops what is left over
    #[test]
    fn test_plan() {
        let a = SyncJobMeta::new("a", "b", "b");
        let b = SyncJobMeta::new("a", "c", "c");
        let c = SyncJobMeta::new("b", "a", "a");
        let running = HashSet::from([&a, &b]);
        let desired = HashSet::from([&b, &c]);

        let (to_start, to_stop) = plan(&running, &desired);

        assert_eq!(to_start, HashSet::from([&c]));
        assert_eq!(to_stop, HashSet::from([&a]));
    }

    /// Test that reconcile starts the syncjobs of the volumes present and
    /// stops those of a volume that disappears
    #[tokio::test]
    async fn test_reconcile() {
        let ctx = setup().unwrap();
        let rootsets = [Rootset {
            keyword: "slides".into(),
            roots: ctx.roots.clone(),
        }];
        let tracer = Tracer::new(&[crate::tracer::Sink::File(
            &ctx.temp_dir.path().join("test.trace"),
        )])
        .await
        .unwrap();
        let move_req = MoveStrategy {
            collision: crate::config::CollisionPolicy::Fail,
            safe: false,
            check: None,
            retries: 1,
        };
        let (command_tx, mut command_rx) = mpsc::channel(100);
        let mut volumes = Volumes::new();
        let mut running = RunningSyncJobs::new();

        // Action: First reconcile starts every syncjob (see test_build_syncjobs)
        reconcile(
            &tracer,
            &command_tx,
            &move_req,
            true,
            &rootsets,
            &mut volumes,
            &mut running,
        )
        .await
        .unwrap();

        // Check: 10 syncjobs, each one asked to be watched
        assert_eq!(running.len(), 10);
        let mut watches = 0;
        while command_rx.try_recv().is_ok() {
            watches += 1;
        }
        assert_eq!(watches, 10);

        // Action: The "els" volume disappears and reconcile runs again
        std::fs::remove_dir_all(ctx.roots[1].join("els")).unwrap();
        reconcile(
            &tracer,
            &command_tx,
            &move_req,
            true,
            &rootsets,
            &mut volumes,
            &mut running,
        )
        .await
        .unwrap();

        // Check: Its 3 syncjobs are stopped, the rest are kept and not restarted
        assert_eq!(running.len(), 7);
        assert!(running.keys().all(|meta| meta.src != "els"));
        assert!(command_rx.try_recv().is_err());
    }

    /// Test which paths count as a change of volumes or slides
    #[test]
    fn test_is_structural() {
        let rootsets = [Rootset {
            keyword: "slides".into(),
            roots: vec![PathBuf::from("/media")],
        }];
        let volumes = Volumes::new();

        assert!(is_structural(&rootsets, &volumes, Path::new("/media")));
        assert!(is_structural(&rootsets, &volumes, Path::new("/media/usb")));
        assert!(!is_structural(
            &rootsets,
            &volumes,
            Path::new("/media/usb/x")
        ));
        assert!(!is_structural(&rootsets, &volumes, Path::new("/mnt/usb")));
    }
}
