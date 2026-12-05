use crate::{
    database::Database,
    migration::{self, Worker as MigrationWorker},
    model::*,
    processing::{Executor, Pool},
    scanner::{self, ScanEvent, ScanRequest, ScanStats},
};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Command {
    Import(Vec<PathBuf>),
    AddRoots(Vec<PathBuf>),
    RemoveRoot(PathBuf),
    MigrateRoot {
        source: PathBuf,
        parent: PathBuf,
    },
    CancelMigration,
    RetryMigration,
    Scan(bool),
    Cancel,
    CreateTag(String),
    RenameTag(i64, String),
    DeleteTag(i64),
    Assign(Vec<i64>, TagAssignment, bool),
    Forget(i64, bool),
    Delete(i64, Vec<DeleteTarget>),
    OpenInExplorer(PathBuf),
    Settings(Settings),
    AppSettings(AppSettings),
    UpdateSettings(UpdateSettings),
    Network(NetworkSettings),
    #[serde(skip)]
    Request(Box<Command>, Sender<Result<(), String>>),
    #[serde(skip)]
    TrackedScan(crate::jobs::ScanJob, bool),
    #[serde(skip)]
    ReceiveUpload(
        crate::jobs::ScanJob,
        Arc<std::sync::Mutex<Option<tempfile::TempPath>>>,
        PathBuf,
    ),
    #[serde(skip)]
    Read(Sender<Result<Snapshot, String>>),
    #[serde(skip)]
    File(i64, Sender<Result<Option<VideoFile>, String>>),
    #[serde(skip)]
    FlushAndShutdown(Sender<Result<(), String>>),
    Shutdown,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Event {
    Snapshot(Snapshot),
    LibraryChanged,
    Settings(Settings),
    AppSettings(AppSettings),
    AppSettingsSaved(Result<AppSettings, String>),
    UpdateSettings(Result<UpdateSettings, String>),
    UpdateSettingsSaved(Result<UpdateSettings, String>),
    Network(crate::model::NetworkStatus),
    Pending,
    Progress {
        done: usize,
        total: usize,
        bytes: u64,
    },
    Status(String),
    Error(String),
    DeleteProgress(DeleteProgress),
    DeleteFinished(DeleteOutcome),
    Stopped,
    MigrationProgress(migration::Progress),
    MigrationFinished(migration::Outcome),
}

pub struct Service {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
    pub executor: Executor,
    join: Option<JoinHandle<()>>,
    shutdown_requested: Arc<AtomicBool>,
}
impl Service {
    pub fn start(data: PathBuf) -> Result<Self> {
        fs::create_dir_all(&data).context("无法创建 data 目录，请将软件放到可写目录")?;
        // Verify write access before creating the UI's worker.
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.join("application.log"))
            .context("data 目录不可写")?;
        let (commands, rx) = unbounded();
        let (tx, events) = unbounded();
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let stop = shutdown_requested.clone();
        let pool = Pool::new(AppSettings::default().concurrency)?;
        let executor = pool.executor();
        let join = thread::Builder::new()
            .name("video-database".into())
            .spawn(move || {
                let mut flushed = None;
                let result = run(data, rx, &tx, &stop, &mut flushed, pool);
                if let Err(e) = &result {
                    let _ = tx.send(Event::Error(format!("{e:#}")));
                }
                // run has returned: database, watcher, scanner and library lock are all closed.
                if let Some(reply) = flushed {
                    let _ = reply.send(result.map_err(|e| format!("{e:#}")));
                }
                let _ = tx.send(Event::Stopped);
            })?;
        Ok(Self {
            commands,
            events,
            executor,
            join: Some(join),
            shutdown_requested,
        })
    }
    pub fn send(&self, command: Command) {
        if matches!(command, Command::Shutdown) {
            self.shutdown_requested.store(true, Ordering::Relaxed);
        }
        let _ = self.commands.send(command);
    }
    pub fn shutdown(&mut self) {
        self.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
    pub fn shutdown_for_update(&mut self) -> Result<(), String> {
        let (tx, rx) = unbounded();
        self.commands
            .send(Command::FlushAndShutdown(tx))
            .map_err(|e| e.to_string())?;
        let result = rx
            .recv()
            .map_err(|_| "资料库服务未能确认保存完成".to_string())?;
        if let Some(join) = self.join.take() {
            join.join().map_err(|_| "资料库服务异常退出".to_string())?;
        }
        result
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ActiveScan {
    join: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    stats: Arc<ScanStats>,
    explicit: Vec<PathBuf>,
    jobs: Vec<crate::jobs::ScanJob>,
}
impl ActiveScan {
    fn finish(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
impl Drop for ActiveScan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.finish();
    }
}

fn run(
    data: PathBuf,
    commands: Receiver<Command>,
    events: &Sender<Event>,
    stop: &AtomicBool,
    flushed: &mut Option<Sender<Result<(), String>>>,
    mut pool: Pool,
) -> Result<()> {
    let instance_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data.join(".instance.lock"))?;
    instance_lock
        .try_lock()
        .context("此资料库已经在另一个窗口中打开，请先关闭另一个程序")?;
    let mut db = Database::open(&data.join("library.sqlite3"))?;
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("application.log"))?;
    let _ = events.send(Event::Settings(db.settings()?));
    let (app_settings, warning) = db.app_settings()?;
    pool.prepare(app_settings.concurrency)?;
    pool.set_limit(app_settings.concurrency);
    let _ = events.send(Event::AppSettings(app_settings));
    if let Some(warning) = warning {
        let _ = events.send(Event::Error(warning));
    }
    let _ = events.send(Event::UpdateSettings(
        db.update_settings().map_err(|e| format!("{e:#}")),
    ));
    if db.migration_journal()?.is_some() {
        let mut recovery = MigrationWorker::recover()?;
        loop {
            let request = recovery.events.recv().context("迁移恢复任务异常退出")?;
            if let migration::Request::Finished(outcome) = request {
                recovery.finish();
                let _ = events.send(Event::MigrationFinished(outcome));
                break;
            }
            if let Some(progress) = migration::answer(&mut db, request) {
                let _ = events.send(Event::MigrationProgress(progress));
            }
        }
    }
    publish(&db, events)?;
    if db.snapshot()?.videos.iter().any(VideoItem::pending) {
        let _ = events.send(Event::Pending);
    }
    let (watch_tx, watch_rx) = unbounded();
    let mut watcher: Option<RecommendedWatcher> =
        notify::recommended_watcher(move |r: notify::Result<notify::Event>| {
            let _ = watch_tx.send(r);
        })
        .ok();
    let mut watched = Vec::<PathBuf>::new();
    update_watches(&db, &mut watcher, &mut watched, events)?;
    let (scan_tx, scan_rx) = unbounded();
    let mut active: Option<ActiveScan> = None;
    let mut rescan = true;
    let mut full = false;
    let mut explicit = db.pending_uploads()?;
    let mut queued_jobs = Vec::<crate::jobs::ScanJob>::new();
    let mut dirty = false;
    let mut pending = false;
    let mut last_scan = Instant::now();
    let mut last_publish = Instant::now();
    let mut last_progress = Instant::now();
    let mut change_at: Option<Instant> = None;
    let mut shutting_down = false;
    let mut settings_error = None;
    let mut migration: Option<MigrationWorker> = None;
    let mut migration_paths: Option<(PathBuf, PathBuf)> = None;
    let mut migration_blocked = db.migration_journal()?.is_some();
    loop {
        if stop.load(Ordering::Relaxed)
            && let Some(scan) = &active
        {
            scan.cancel.store(true, Ordering::Relaxed);
        }
        match commands.recv_timeout(Duration::from_millis(if migration.is_some() {
            5
        } else {
            75
        })) {
            Ok(Command::FlushAndShutdown(reply)) => {
                *flushed = Some(reply);
                if let Some(error) = settings_error.take() {
                    anyhow::bail!("设置尚未保存：{error}");
                }
                shutting_down = true;
                if let Some(a) = &active {
                    a.cancel.store(true, Ordering::Relaxed);
                }
            }
            Ok(Command::Shutdown) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                shutting_down = true;
                if let Some(a) = &active {
                    a.cancel.store(true, Ordering::Relaxed);
                }
            }
            Ok(Command::File(id, reply)) => {
                let _ = reply.send(db.visible_file(id).map_err(|e| format!("{e:#}")));
            }
            Ok(Command::Read(reply)) => {
                let _ = reply.send(db.snapshot().map_err(|e| format!("{e:#}")));
            }
            Ok(command) => {
                let (command, reply) = match command {
                    Command::Request(command, reply) => (*command, Some(reply)),
                    command => (command, None),
                };
                let retry_migration = matches!(command, Command::RetryMigration);
                if (migration.is_some() || migration_blocked)
                    && !matches!(
                        command,
                        Command::CancelMigration
                            | Command::RetryMigration
                            | Command::Settings(_)
                            | Command::AppSettings(_)
                            | Command::UpdateSettings(_)
                            | Command::OpenInExplorer(_)
                    )
                {
                    let reason = "迁移尚未结束，请等待完成或重试清理。";
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(reason.into()));
                        continue;
                    }
                    if let Command::Delete(_, targets) = command {
                        let _ = events.send(Event::DeleteFinished(DeleteOutcome {
                            total: targets.len(),
                            deleted: 0,
                            failures: targets
                                .into_iter()
                                .map(|target| DeleteFailure {
                                    path: target.path,
                                    reason: reason.into(),
                                })
                                .collect(),
                        }));
                    } else {
                        let _ = events.send(Event::Error(reason.into()));
                    }
                    continue;
                }
                let result = (|| -> Result<()> {
                    match command {
                        Command::CancelMigration => {
                            if let Some(worker) = &migration {
                                worker.cancel();
                            }
                        }
                        Command::MigrateRoot { source, parent } => {
                            let result = (|| -> Result<MigrationWorker> {
                                let protected = vec![
                                    data.clone(),
                                    std::env::current_exe()?
                                        .parent()
                                        .context("程序路径无效")?
                                        .to_path_buf(),
                                ];
                                let (source, destination) =
                                    migration::destination(&source, &parent, &protected)?;
                                db.validate_migration(&source, &destination)?;
                                if let Some(a) = &active {
                                    a.cancel.store(true, Ordering::Relaxed);
                                }
                                if let Some(mut a) = active.take() {
                                    a.finish();
                                    explicit.extend(a.explicit.iter().cloned());
                                }
                                for event in scan_rx.try_iter() {
                                    if let ScanEvent::Retry(path) = &event {
                                        explicit.push(path.clone());
                                    }
                                    apply_scan(event, &mut db, &mut dirty, &mut pending, &mut log)?;
                                }
                                if let Some(watcher) = &mut watcher {
                                    for path in watched.drain(..) {
                                        let _ = watcher.unwatch(&path);
                                    }
                                }
                                let worker = MigrationWorker::start(
                                    source.clone(),
                                    parent,
                                    protected,
                                    false,
                                )?;
                                migration_paths = Some((source, destination));
                                Ok(worker)
                            })();
                            match result {
                                Ok(worker) => {
                                    migration = Some(worker);
                                    let _ = events.send(Event::MigrationProgress(
                                        migration::Progress::preparing(),
                                    ));
                                }
                                Err(error) => {
                                    update_watches(&db, &mut watcher, &mut watched, events)?;
                                    let _ =
                                        events.send(Event::MigrationFinished(migration::Outcome {
                                            message: format!("未开始迁移：{error:#}"),
                                            retry: false,
                                        }));
                                }
                            }
                        }
                        Command::RetryMigration => {
                            if migration.is_none() && db.migration_journal()?.is_some() {
                                migration = Some(MigrationWorker::recover()?);
                                let _ =
                                    events.send(Event::MigrationProgress(migration::Progress {
                                        cancellable: false,
                                        ..migration::Progress::preparing()
                                    }));
                            } else if migration.is_none() {
                                migration_blocked = false;
                                let _ = events.send(Event::MigrationFinished(migration::Outcome {
                                    message: "迁移已结束，无需继续清理。".into(),
                                    retry: false,
                                }));
                            }
                        }
                        Command::ReceiveUpload(mut job, staging, requested) => {
                            let staging = staging.lock().unwrap().take().context("上传已处理")?;
                            let saved = db.publish_upload(staging, &requested)?;
                            explicit.push(saved.clone());
                            job.set_uploaded_path(saved);
                            queued_jobs.push(job);
                            rescan = true;
                        }
                        Command::TrackedScan(job, verify) => {
                            for path in job.paths() {
                                explicit.push(path.clone());
                            }
                            full |= verify;
                            rescan = true;
                            queued_jobs.push(job);
                        }
                        Command::Import(paths) => {
                            for p in paths {
                                explicit.push(scanner::normalize(&p)?);
                            }
                            rescan = true;
                        }
                        Command::AddRoots(paths) => {
                            for p in paths {
                                let p = scanner::normalize(&p)?;
                                if !p.is_dir() {
                                    anyhow::bail!("请选择文件夹");
                                }
                                db.add_root(&p)?;
                            }
                            update_watches(&db, &mut watcher, &mut watched, events)?;
                            rescan = true;
                            dirty = true;
                        }
                        Command::RemoveRoot(path) => {
                            db.remove_root(&path)?;
                            update_watches(&db, &mut watcher, &mut watched, events)?;
                            dirty = true;
                        }
                        Command::Scan(verify) => {
                            full |= verify;
                            rescan = true;
                        }
                        Command::Cancel => {
                            if let Some(a) = &active {
                                a.cancel.store(true, Ordering::Relaxed);
                            }
                            rescan = false;
                            full = false;
                            explicit.clear();
                            queued_jobs.clear();
                            change_at = None;
                        }
                        Command::CreateTag(name) => {
                            db.create_tag(&name)?;
                            dirty = true;
                        }
                        Command::RenameTag(id, name) => {
                            db.rename_tag(id, &name)?;
                            dirty = true;
                        }
                        Command::DeleteTag(id) => {
                            db.delete_tag(id)?;
                            dirty = true;
                        }
                        Command::Assign(ids, tag, accept) => {
                            db.assign(&ids, tag, accept)?;
                            dirty = true;
                        }
                        Command::Forget(id, pending_only) => {
                            db.forget(&[id], pending_only)?;
                            dirty = true;
                        }
                        Command::Delete(video_id, targets) => {
                            let mut outcome = DeleteOutcome {
                                total: targets.len(),
                                ..Default::default()
                            };
                            let progress = |stage, completed, path| {
                                let _ = events.send(Event::DeleteProgress(DeleteProgress {
                                    stage,
                                    completed,
                                    total: targets.len(),
                                    path,
                                }));
                            };
                            progress(DeleteStage::Preparing, 0, None);
                            let preparation = (|| -> Result<()> {
                                anyhow::ensure!(
                                    !targets.is_empty(),
                                    "未选择文件，请重新确认删除路径。"
                                );
                                // Reject the entire request if it contains another video's copies.
                                for target in &targets {
                                    anyhow::ensure!(
                                        db.matches_delete_target(video_id, target)?,
                                        "记录已变化或包含其他视频，未删除。请重新选择文件。"
                                    );
                                }
                                // Destructive operations are serialized after cancelling the scanner,
                                // so stale scan results cannot resurrect a just-deleted file.
                                progress(DeleteStage::WaitingForScan, 0, None);
                                if let Some(a) = &active {
                                    a.cancel.store(true, Ordering::Relaxed);
                                }
                                if let Some(mut a) = active.take() {
                                    a.finish();
                                }
                                while let Ok(e) = scan_rx.try_recv() {
                                    apply_scan(e, &mut db, &mut dirty, &mut pending, &mut log)?;
                                }
                                Ok(())
                            })();
                            if let Err(error) = preparation {
                                let reason = format!("未删除：{error:#}");
                                outcome.failures = targets
                                    .iter()
                                    .map(|target| DeleteFailure {
                                        path: target.path.clone(),
                                        reason: reason.clone(),
                                    })
                                    .collect();
                                if outcome.failures.is_empty() {
                                    outcome.failures.push(DeleteFailure {
                                        path: PathBuf::new(),
                                        reason,
                                    });
                                }
                            } else {
                                for (index, target) in targets.iter().enumerate() {
                                    progress(
                                        DeleteStage::Verifying,
                                        index,
                                        Some(target.path.clone()),
                                    );
                                    let result = (|| -> Result<()> {
                                        anyhow::ensure!(
                                            !stop.load(Ordering::Relaxed),
                                            "程序正在退出，此文件未删除。"
                                        );
                                        anyhow::ensure!(
                                            db.matches_delete_target(video_id, target)?,
                                            "记录已变化，未删除。请重新选择文件。"
                                        );
                                        let found = scanner::fingerprint(
                                            &target.path,
                                            false,
                                            stop,
                                            &ScanStats::default(),
                                        )
                                        .map_err(|error| {
                                            delete_io_error("无法校验文件，未删除", error)
                                        })?;
                                        anyhow::ensure!(
                                            found.hash == target.hash,
                                            "文件内容已变化，未删除。请重新扫描后核对文件。"
                                        );
                                        progress(
                                            DeleteStage::Removing,
                                            index,
                                            Some(target.path.clone()),
                                        );
                                        fs::remove_file(&target.path).map_err(|error| {
                                            delete_io_error(
                                                "无法删除文件，记录已保留",
                                                error.into(),
                                            )
                                        })?;
                                        outcome.deleted += 1;
                                        dirty = true;
                                        db.remove_file(target.file_id).context(
                                    "文件已从磁盘删除，但资料库记录更新失败。请重新扫描修复记录"
                                )?;
                                        Ok(())
                                    })();
                                    if let Err(error) = result {
                                        outcome.failures.push(DeleteFailure {
                                            path: target.path.clone(),
                                            reason: format!("{error:#}"),
                                        });
                                    }
                                }
                            }
                            for failure in &outcome.failures {
                                let _ = writeln!(
                                    log,
                                    "删除：{}\n{}",
                                    failure.path.display(),
                                    failure.reason
                                );
                            }
                            // Publish updated records before reporting completion so a new
                            // confirmation cannot use a snapshot from before this operation.
                            if let Err(error) = publish(&db, events) {
                                outcome.failures.push(DeleteFailure {
                                    path: data.join("library.sqlite3"),
                                    reason: format!(
                                        "删除后刷新资料库失败，请重新打开软件：{error:#}"
                                    ),
                                });
                            }
                            let _ = events.send(Event::DeleteFinished(outcome));
                        }
                        Command::OpenInExplorer(path) => crate::explorer::open(&path)?,
                        Command::Settings(settings) => {
                            let saved = db.save_settings(&settings);
                            settings_error = saved.as_ref().err().map(|e| format!("{e:#}"));
                            saved?;
                        }
                        Command::AppSettings(settings) => {
                            let result = (|| -> Result<AppSettings> {
                                pool.prepare(settings.concurrency)?;
                                db.save_app_settings(&settings)?;
                                pool.set_limit(settings.concurrency);
                                Ok(settings)
                            })()
                            .map_err(|e| format!("{e:#}"));
                            let _ = events.send(Event::AppSettingsSaved(result));
                        }
                        Command::UpdateSettings(settings) => {
                            let result = db
                                .save_update_settings(&settings)
                                .map(|_| settings)
                                .map_err(|e| format!("{e:#}"));
                            let _ = events.send(Event::UpdateSettingsSaved(result));
                        }
                        Command::FlushAndShutdown(_)
                        | Command::File(..)
                        | Command::Read(_)
                        | Command::Request(_, _) => unreachable!(),
                        Command::Network(_) => anyhow::bail!("网络设置需由服务宿主处理"),
                        Command::Shutdown => {}
                    }
                    Ok(())
                })();
                if let Some(reply) = reply {
                    let _ = reply.send(result.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")));
                } else if let Err(e) = result {
                    let message = format!("{e:#}");
                    let _ = writeln!(log, "{message}");
                    if retry_migration {
                        let _ = events.send(Event::MigrationFinished(migration::Outcome {
                            message,
                            retry: true,
                        }));
                    } else {
                        let _ = events.send(Event::Error(message));
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
        if (shutting_down || stop.load(Ordering::Relaxed))
            && let Some(worker) = &migration
        {
            worker.cancel();
        }
        if let Some(worker) = &migration {
            let requests: Vec<_> = worker.events.try_iter().collect();
            for request in requests {
                if let migration::Request::Finished(outcome) = request {
                    if let Some(mut worker) = migration.take() {
                        worker.finish();
                    }
                    migration_blocked = db.migration_journal()?.is_some();
                    // Preserve manual imports outside this root; remap suspended requests inside it.
                    if let Some((source, destination)) = migration_paths.take()
                        && db.snapshot()?.roots.contains(&destination)
                    {
                        for path in &mut explicit {
                            if let Some(relative) = migration::relative_under(path, &source) {
                                *path = destination.join(relative);
                            }
                        }
                    }
                    watch_rx.try_iter().for_each(drop);
                    change_at = None;
                    rescan = true;
                    dirty = true;
                    update_watches(&db, &mut watcher, &mut watched, events)?;
                    publish(&db, events)?;
                    let _ = events.send(Event::MigrationFinished(outcome));
                } else if let Some(progress) = migration::answer(&mut db, request) {
                    let _ = events.send(Event::MigrationProgress(progress));
                }
            }
        }
        if shutting_down && migration.is_none() {
            drop(watcher.take());
            if let Some(mut a) = active.take() {
                a.finish();
            }
            if flushed.is_some() {
                for event in scan_rx.try_iter() {
                    apply_scan(event, &mut db, &mut dirty, &mut pending, &mut log)?;
                }
            }
            break;
        }
        // A watcher queue is bounded by draining every tick, including noisy file copies.
        for event in watch_rx.try_iter() {
            match event {
                Ok(e)
                    if !matches!(e.kind, notify::EventKind::Access(_))
                        && e.paths.iter().any(|p| {
                            !p.starts_with(&data)
                                && (scanner::is_video(p) || p.is_dir() || p.extension().is_none())
                        }) =>
                {
                    change_at = Some(Instant::now())
                }
                Err(e) => {
                    let _ = writeln!(log, "文件夹监听：{e}");
                    rescan = true;
                }
                _ => {}
            }
        }
        if change_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)) {
            rescan = true;
            change_at = None;
        }
        if last_scan.elapsed() >= Duration::from_secs(60) {
            rescan = true;
        }
        for event in scan_rx.try_iter() {
            if let ScanEvent::Retry(path) = &event {
                explicit.push(path.clone());
                continue;
            }
            if matches!(event, ScanEvent::Finished) {
                if let Some(mut a) = active.take() {
                    a.finish();
                    let cancelled = a.cancel.load(Ordering::Relaxed);
                    let deferred = a.stats.deferred.load(Ordering::Relaxed);
                    for job in &mut a.jobs {
                        job.finish(cancelled, &a.stats);
                    }
                    let status = if cancelled {
                        "扫描已取消".to_string()
                    } else {
                        format!(
                            "扫描完成 · {} 个文件已处理 · {deferred} 个稍后重试",
                            a.stats.done.load(Ordering::Relaxed)
                        )
                    };
                    let _ = events.send(Event::Status(status));
                    last_scan = Instant::now();
                }
                dirty = true;
                if pending {
                    let _ = events.send(Event::Pending);
                    pending = false;
                }
            } else {
                let found = match &event {
                    ScanEvent::Found(f) if f.explicit => Some(f.path.clone()),
                    _ => None,
                };
                let result = apply_scan(event, &mut db, &mut dirty, &mut pending, &mut log);
                if let Some(path) = found
                    && let Some(scan) = &mut active
                {
                    for job in &mut scan.jobs {
                        job.observed(&path, &result);
                    }
                }
                if let Err(e) = result {
                    let _ = events.send(Event::Error(format!("数据库更新失败：{e:#}")));
                }
            }
        }
        if active.is_none()
            && migration.is_none()
            && !migration_blocked
            && rescan
            && !stop.load(Ordering::Relaxed)
        {
            let request = ScanRequest {
                roots: db.snapshot()?.roots,
                known: db.files()?,
                explicit: std::mem::take(&mut explicit),
                full,
                durations: db.duration_status(full)?,
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let scan_explicit = request.explicit.clone();
            let stats = Arc::new(ScanStats::default());
            let (tx, c, s) = (scan_tx.clone(), cancel.clone(), stats.clone());
            let executor = pool.executor();
            let join = thread::Builder::new()
                .name("video-scan".into())
                .spawn(move || scanner::scan(request, tx, c, s, executor))?;
            for job in &queued_jobs {
                job.running(&stats);
            }
            active = Some(ActiveScan {
                join: Some(join),
                cancel,
                stats,
                explicit: scan_explicit,
                jobs: std::mem::take(&mut queued_jobs),
            });
            rescan = false;
            full = false;
            let _ = events.send(Event::Status("正在扫描…".into()));
            // Report activity immediately, including directory enumeration before
            // the first file count is available.
            let _ = events.send(Event::Progress {
                done: 0,
                total: 0,
                bytes: 0,
            });
        }
        if last_progress.elapsed() >= Duration::from_millis(250) {
            if let Some(a) = &active {
                for job in &a.jobs {
                    job.running(&a.stats);
                }
                let _ = events.send(Event::Progress {
                    done: a.stats.done.load(Ordering::Relaxed),
                    total: a.stats.total.load(Ordering::Relaxed),
                    bytes: a.stats.bytes.load(Ordering::Relaxed),
                });
            }
            last_progress = Instant::now();
        }
        if dirty && (active.is_none() || last_publish.elapsed() >= Duration::from_millis(500)) {
            publish(&db, events)?;
            dirty = false;
            last_publish = Instant::now();
        }
    }
    Ok(())
}

fn publish(db: &Database, events: &Sender<Event>) -> Result<()> {
    let _ = events.send(Event::Snapshot(db.snapshot()?));
    Ok(())
}
fn delete_io_error(action: &str, error: anyhow::Error) -> anyhow::Error {
    let hint = match error.downcast_ref::<std::io::Error>() {
        Some(error) => match error.raw_os_error() {
            Some(32 | 33) => "文件正被其他程序占用，请关闭占用程序后重试。",
            Some(5) => "访问被拒绝，请检查文件权限和只读属性后重试。",
            Some(2 | 3) => "文件或所在文件夹已移动、删除或离线，请检查路径后重新扫描。",
            _ => "请检查文件、磁盘或网络连接后重试。",
        },
        None => "请重新扫描并核对文件后重试。",
    };
    anyhow::anyhow!("{action}。{hint}\n{error:#}")
}
fn apply_scan(
    event: ScanEvent,
    db: &mut Database,
    dirty: &mut bool,
    pending: &mut bool,
    log: &mut fs::File,
) -> Result<()> {
    match event {
        ScanEvent::Found(f) => {
            *pending |= db.observe(&f)?;
            *dirty = true;
        }
        ScanEvent::Availability(path, a) => {
            db.availability(&path, a)?;
            *dirty = true;
        }
        ScanEvent::Duration(hash, duration_ms) => {
            db.set_duration(&hash, duration_ms)?;
            *dirty = true;
        }
        ScanEvent::Warning(w) => {
            let _ = writeln!(log, "{w}");
        }
        ScanEvent::Finished | ScanEvent::Retry(_) => {}
    }
    Ok(())
}
fn update_watches(
    db: &Database,
    watcher: &mut Option<RecommendedWatcher>,
    watched: &mut Vec<PathBuf>,
    events: &Sender<Event>,
) -> Result<()> {
    if let Some(watcher) = watcher {
        for path in watched.drain(..) {
            let _ = watcher.unwatch(&path);
        }
        for root in db.snapshot()?.roots {
            if watched.iter().any(|parent| root.starts_with(parent)) {
                continue;
            }
            match watcher.watch(&root, RecursiveMode::Recursive) {
                Ok(()) => watched.push(root),
                Err(e) => {
                    let _ = events.send(Event::Status(format!(
                        "监听暂不可用，仍会定期扫描：{} ({e})",
                        root.display()
                    )));
                }
            }
        }
    }
    Ok(())
}
