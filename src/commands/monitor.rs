use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::ControlFlow,
    path::{Path, PathBuf},
    thread::JoinHandle,
    time::Duration,
};

use anyhow::Context;
use crossbeam_channel::{Receiver, Sender};
use log::{debug, error, info, warn};

use crate::{
    cache::Cache,
    commands::{
        TimeMachine,
        monitor::monitor_details::{
            DebouncerControl, MonitorControl, PendingEvents, TimeMachineControl,
        },
        rules::Whitelist,
    },
    config::Config,
};

const EVENT_QUEUE_SIZE: usize = 128;

struct HandleEventContext<'a> {
    config: &'a mut Config,
    config_file_path: &'a Path,
    whitelist: &'a mut Whitelist,
    monitor: &'a mut Monitor,
    cache: &'a mut Cache,
    dry_run: bool,
    details: bool,
    is_timemachine_running: bool,
}

fn handle_event(
    context: &mut HandleEventContext<'_>,
    event: Event,
) -> Result<ControlFlow<()>, anyhow::Error> {
    match event {
        Event::ReloadConfiguration => reload_configuration(context)?,
        Event::InitialScan => {
            super::run::execute(
                context.config,
                context.cache,
                context.dry_run,
                context.details,
            )?;
        }
        Event::ScanPaths(dirty_paths) => scan_paths(context, &dirty_paths)?,
        Event::TimeMachineBackupFinished => {
            context.is_timemachine_running = false;
        }
        Event::Shutdown => return Ok(ControlFlow::Break(())),
    }
    Ok(ControlFlow::Continue(()))
}

fn reload_configuration(context: &mut HandleEventContext<'_>) -> anyhow::Result<()> {
    match context.config.reload_file(context.config_file_path) {
        Ok(()) => {
            *context.whitelist = Whitelist::new(&context.config.whitelist_patterns)?;
            context
                .monitor
                .set_watched_paths(&context.config.search_directories);
            context
                .monitor
                .set_debounce_duration(context.config.debounce_duration);
            debug!("Configuration reloaded");
            context.monitor.push_event(Event::InitialScan);
        }
        Err(error) => {
            warn!(
                "Failed to reload configuration '{}': {}",
                context.config_file_path.display(),
                error
            );
            warn!("Due to an error the configuration stay unchanged");
        }
    }

    Ok(())
}

fn scan_paths(
    context: &mut HandleEventContext<'_>,
    dirty_paths: &BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    let dirty_paths: BTreeSet<PathBuf> = dirty_paths
        .iter()
        .map(|path| super::resolve_parent(path))
        .collect();
    let mut repositories_to_scan =
        find_repositories_to_scan(&dirty_paths, context.config, context.cache)?;

    while let Some((repository_to_scan, changed_paths)) = repositories_to_scan.pop_first() {
        for repository_path in scan_repository(context, &repository_to_scan, &changed_paths)? {
            repositories_to_scan.entry(repository_path).or_default();
        }
    }

    Ok(())
}

fn scan_repository(
    context: &mut HandleEventContext<'_>,
    repository_to_scan: &Path,
    changed_paths: &[&Path],
) -> anyhow::Result<Vec<PathBuf>> {
    if context
        .cache
        .find_covering_path(repository_to_scan)?
        .is_some()
    {
        debug!(
            "Skipping repository '{}', it is already excluded",
            repository_to_scan.display()
        );
        return Ok(Vec::new());
    }

    debug!("Scanning repository '{}'", repository_to_scan.display());
    let mut exclusions = Vec::new();
    super::rules::find_paths_to_exclude_from_backup(
        repository_to_scan,
        context.whitelist,
        &mut exclusions,
    )?;
    super::sort_and_dedup(&mut exclusions);

    let diff = context
        .cache
        .find_diff_created_by(repository_to_scan, &exclusions)?;

    super::apply_unchanged_exclusions::<TimeMachine>(&exclusions, &diff, context.dry_run);

    if diff.added.is_empty() && diff.removed.is_empty() {
        debug!(
            "No changes in repository '{}'",
            repository_to_scan.display()
        );
        return Ok(Vec::new());
    }

    if context.details {
        info!(
            "Detected {} changed {} in '{}'",
            changed_paths.len(),
            crate::text::plural("path", changed_paths.len()),
            repository_to_scan.display()
        );
        for changed_path in changed_paths {
            info!("~ {}", changed_path.display());
        }
    }

    let paths_failed_to_add =
        super::apply_diff_and_print::<TimeMachine>(&diff, context.dry_run, context.details);

    if context.dry_run {
        return Ok(Vec::new());
    }

    update_cache(context, repository_to_scan, &diff, &paths_failed_to_add)
}

fn update_cache(
    context: &mut HandleEventContext<'_>,
    repository_to_scan: &Path,
    diff: &crate::diff::Diff,
    paths_failed_to_add: &HashSet<PathBuf>,
) -> anyhow::Result<Vec<PathBuf>> {
    if !diff.removed.is_empty() {
        context
            .cache
            .remove_paths(diff.removed.iter(), repository_to_scan)?;
    }
    let added_paths: Vec<&PathBuf> = diff
        .added
        .iter()
        .filter(|path| !paths_failed_to_add.contains(*path))
        .collect();
    context.cache.add_paths(added_paths.iter().map(|path| {
        crate::diff::Exclusion::new((*path).clone(), repository_to_scan.to_path_buf())
    }))?;

    for added_path in added_paths {
        let covered_paths = context.cache.remove_paths_under(added_path)?;

        for error in crate::timemachine::remove_exclusions(covered_paths.iter()) {
            warn!("Error: {}: {}", error.path.display(), error.message);
        }
    }

    let uncovered_directories: BTreeSet<PathBuf> = diff
        .removed
        .iter()
        .filter(|path| path.is_dir())
        .cloned()
        .collect();
    let mut repositories = Vec::new();

    if let Some((rx, thread_handle)) = crate::git::find_repositories(
        &uncovered_directories,
        &context.config.ignored_directories,
        context.config.threads,
    ) {
        repositories.extend(rx.iter());
        super::join_thread(thread_handle)?;
    }

    Ok(repositories)
}

/// Search the repositories related to some paths.
/// The repositories listed are in one of the search directories.
///
/// A path is skipped only when both of these hold, because each one alone leaves a way for the
/// scan of the repository to report something new:
/// - a cached exclusion already covers one of its ancestors: otherwise the path is a new entry of
///   `git ls-files`, so a new exclusion to add. A path that was deleted is covered by this too:
///   an exclusion to remove is never covered by another one, because `git ls-files --directory`
///   collapses, so the cache never holds both a directory and something under it;
/// - it is ignored: a path that is not ignored stops `git ls-files --directory` from collapsing
///   its directory, so the exclusion of that directory must be removed.
///
/// The repository is scanned as soon as one of its paths is not skipped.
fn find_repositories_to_scan<'a>(
    paths: &'a BTreeSet<PathBuf>,
    config: &Config,
    cache: &Cache,
) -> Result<BTreeMap<PathBuf, Vec<&'a Path>>, anyhow::Error> {
    let mut paths_by_repository: BTreeMap<PathBuf, Vec<&Path>> = BTreeMap::new();

    for path in paths {
        if let Some(repository_path) = crate::git::find_parent_repository(path)
            && super::rules::scan_skip_reason(&repository_path, config).is_none()
        {
            paths_by_repository
                .entry(repository_path)
                .or_default()
                .push(path.as_path());
        }
    }

    let mut repositories = BTreeMap::new();

    for (repository_path, repository_paths) in paths_by_repository {
        let mut scan = false;

        for path in &repository_paths {
            if !cache.contains_ancestor_of(path)? {
                scan = true;
                break;
            }
        }

        // Checking whether the paths are ignored costs a git process, so it runs once for the
        // whole batch and only when the cheap checks did not already settle the repository.
        if scan || crate::git::contains_not_ignored_path(&repository_path, &repository_paths) {
            repositories.insert(repository_path, repository_paths);
        }
    }

    Ok(repositories)
}

pub fn execute(
    config_file_path: impl AsRef<Path>,
    global_gitignore_path: Option<&PathBuf>,
    cache: &mut Cache,
    dry_run: bool,
    details: bool,
) -> Result<(), anyhow::Error> {
    let config_file_path = std::path::absolute(&config_file_path).with_context(|| {
        format!(
            "Failed to get the absolute path for '{}'",
            config_file_path.as_ref().display()
        )
    })?;
    let mut config = Config::load_or_create_file(&config_file_path)?;
    let mut whitelist = Whitelist::new(&config.whitelist_patterns)?;
    // Start the monitor before calling `super::run` to ensure the signals handlers are setup as soon as possible.
    let mut monitor = Monitor::new()?;

    monitor.push_event(Event::InitialScan);
    monitor.set_configuration_file(&config_file_path);
    if let Some(global_gitignore_path) = global_gitignore_path.as_ref() {
        monitor.set_global_gitignore(global_gitignore_path);
    }
    monitor.set_watched_paths(&config.search_directories);
    monitor.set_debounce_duration(config.debounce_duration);

    let mut context = HandleEventContext {
        config: &mut config,
        config_file_path: &config_file_path,
        whitelist: &mut whitelist,
        monitor: &mut monitor,
        cache,
        dry_run,
        details,
        is_timemachine_running: false,
    };
    let mut pending_events = PendingEvents::default();

    'outer: while let Some(event) = context.monitor.get_event() {
        if !context.is_timemachine_running
            && event.can_be_delayed()
            && is_time_machine_running_logged()
        {
            info!("Time Machine backup started");
            context.monitor.start_timemachine_monitoring();
            context.is_timemachine_running = true;
        }

        if matches!(event, Event::TimeMachineBackupFinished) {
            info!("Time Machine backup finished");
            context.is_timemachine_running = false;
            while let Some(event) = pending_events.take_next() {
                if handle_event(&mut context, event)?.is_break() {
                    break 'outer;
                }
            }
            continue;
        }

        if context.is_timemachine_running && event.can_be_delayed() {
            debug!("Time Machine is backing up, delaying event");
            pending_events.insert(event);
        } else if handle_event(&mut context, event)?.is_break() {
            break;
        }
    }

    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Event {
    /// Request to reload the configuration
    ReloadConfiguration,
    /// Signal Time machine backup finished
    TimeMachineBackupFinished,
    /// Request to perform the initial scan
    InitialScan,
    /// Request to scan the repositories containing some paths
    ScanPaths(BTreeSet<PathBuf>),
    /// Shutdown
    ///
    /// Keep this constant the last one to ensure this event will be the last to
    /// be processed.
    Shutdown,
}

impl Event {
    pub fn can_be_delayed(&self) -> bool {
        match self {
            Event::ReloadConfiguration | Event::TimeMachineBackupFinished | Event::Shutdown => {
                false
            }
            Event::InitialScan | Event::ScanPaths(_) => true,
        }
    }
}

struct Monitor {
    control_sender: Sender<MonitorControl>,
    debouncer_control_sender: Sender<DebouncerControl>,
    timemachine_control_sender: Sender<TimeMachineControl>,
    signals_handle: signal_hook::iterator::Handle,
    event_receiver_final: Receiver<Event>,
    thread_handles: Vec<JoinHandle<()>>,
    pending_events: BTreeSet<Event>,
}

impl Monitor {
    pub fn new() -> anyhow::Result<Self> {
        let (event_sender_to_debouncer, event_receiver_debouncer) =
            crossbeam_channel::bounded(EVENT_QUEUE_SIZE);
        let (debouncer_thread_handle, debouncer_control_sender, event_receiver_final) =
            monitor_details::spawn_debouncer_thread(event_receiver_debouncer)?;
        let (signals_thread_handle, signals_handle) =
            monitor_details::spawn_signals_thread(event_sender_to_debouncer.clone())?;
        let (monitor_thread_handle, monitor_control_sender) =
            monitor_details::spawn_monitor_thread(event_sender_to_debouncer.clone())?;
        let (timemachine_thread_handle, timemachine_control_sender) =
            monitor_details::spawn_timemachine_thread(event_sender_to_debouncer.clone())?;

        Ok(Self {
            control_sender: monitor_control_sender,
            debouncer_control_sender,
            timemachine_control_sender,
            signals_handle,
            event_receiver_final,
            thread_handles: vec![
                signals_thread_handle,
                debouncer_thread_handle,
                monitor_thread_handle,
                timemachine_thread_handle,
            ],
            pending_events: BTreeSet::new(),
        })
    }

    pub fn push_event(&mut self, event: Event) {
        self.pending_events.insert(event);
    }

    pub fn get_event(&mut self) -> Option<Event> {
        if let Some(event) = self.pending_events.pop_first() {
            return Some(event);
        }

        self.event_receiver_final.recv().ok()
    }

    pub fn set_configuration_file(&mut self, path: impl AsRef<Path>) {
        let _ = self
            .control_sender
            .send(MonitorControl::SetConfigurationFile(
                path.as_ref().to_path_buf(),
            ));
    }

    pub fn set_global_gitignore(&mut self, path: impl AsRef<Path>) {
        let _ = self.control_sender.send(MonitorControl::SetGlobalGitIgnore(
            path.as_ref().to_path_buf(),
        ));
    }

    pub fn set_watched_paths(&mut self, paths: &BTreeSet<PathBuf>) {
        let (registered_sender, registered_receiver) = crossbeam_channel::bounded(1);
        let _ = self.control_sender.send(MonitorControl::SetWatchedPaths(
            paths.clone(),
            registered_sender,
        ));
        let _ = registered_receiver.recv();
    }

    pub fn set_debounce_duration(&mut self, duration: Duration) {
        let _ = self
            .debouncer_control_sender
            .send(DebouncerControl::SetDebounceDuration(duration));
    }

    pub fn start_timemachine_monitoring(&mut self) {
        let _ = self
            .timemachine_control_sender
            .send(TimeMachineControl::ResumeMonitoring);
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

        self.signals_handle.close();
        let _ = self.control_sender.send(MonitorControl::Shutdown);
        let _ = self
            .timemachine_control_sender
            .send(TimeMachineControl::Shutdown);
        while let Some(handle) = self.thread_handles.pop() {
            while !handle.is_finished() {
                if let Err(crossbeam_channel::RecvTimeoutError::Disconnected) =
                    self.event_receiver_final.recv_timeout(DRAIN_POLL_INTERVAL)
                {
                    break;
                }
            }
            if let Err(error) = super::join_thread(handle) {
                error!("Failed to join thread: {error}");
            }
        }
    }
}

fn is_time_machine_running_logged() -> bool {
    log_status(crate::timemachine::is_time_machine_running())
}

fn log_status(status: anyhow::Result<bool>) -> bool {
    match status {
        Ok(running) => running,
        Err(error) => {
            warn!("Failed to query Time Machine status: {error}");
            false
        }
    }
}

mod monitor_details {
    use std::{
        collections::BTreeSet,
        ops::ControlFlow,
        path::PathBuf,
        thread::JoinHandle,
        time::{Duration, Instant},
    };

    use anyhow::Context;
    use crossbeam_channel::{Receiver, Sender, select};
    use log::debug;
    use notify::Watcher;

    use super::EVENT_QUEUE_SIZE;

    const SEND_TIMEOUT: Duration = Duration::from_millis(50);

    fn send_event_while_blocked(
        sender: &Sender<super::Event>,
        mut event: super::Event,
        mut while_blocked: impl FnMut(&mut super::Event) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        loop {
            match sender.send_timeout(event, SEND_TIMEOUT) {
                Ok(()) | Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => {
                    return ControlFlow::Continue(());
                }
                Err(crossbeam_channel::SendTimeoutError::Timeout(not_sent)) => {
                    event = not_sent;
                    while_blocked(&mut event)?;
                }
            }
        }
    }

    pub fn spawn_signals_thread(
        event_sender: Sender<super::Event>,
    ) -> anyhow::Result<(JoinHandle<()>, signal_hook::iterator::Handle)> {
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
        ])
        .context("Failed to setup signals hooks")?;
        let signals_handle = signals.handle();

        let thread_handle = std::thread::Builder::new()
            .name("Signals Thread".to_string())
            .spawn(move || {
                debug!("Signals thread starts");
                if signals.into_iter().next().is_some() {
                    let _ = event_sender.send(crate::commands::monitor::Event::Shutdown);
                }
                debug!("Signals thread shutdowns");
            })?;

        Ok((thread_handle, signals_handle))
    }

    pub enum MonitorControl {
        SetWatchedPaths(BTreeSet<PathBuf>, Sender<()>),
        SetConfigurationFile(PathBuf),
        SetGlobalGitIgnore(PathBuf),
        Shutdown,
    }

    #[derive(Default)]
    pub struct PendingEvents {
        events: BTreeSet<super::Event>,
        paths_to_scan: BTreeSet<PathBuf>,
    }

    impl PendingEvents {
        pub fn insert(&mut self, event: super::Event) {
            match event {
                super::Event::ScanPaths(paths) => self.extend_paths(paths),
                event => {
                    self.events.insert(event);
                }
            }
        }

        fn extend_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
            self.paths_to_scan.extend(paths);
        }

        pub fn take_next(&mut self) -> Option<super::Event> {
            if let Some(event) = self.events.pop_first() {
                return Some(event);
            }

            if self.paths_to_scan.is_empty() {
                return None;
            }

            Some(super::Event::ScanPaths(std::mem::take(
                &mut self.paths_to_scan,
            )))
        }

        fn merge_into(&mut self, event: &mut super::Event) {
            if let super::Event::ScanPaths(paths) = event {
                paths.append(&mut self.paths_to_scan);
            }
        }

        fn send_all<C>(
            &mut self,
            sender: &Sender<super::Event>,
            control_receiver: &Receiver<C>,
        ) -> Vec<C> {
            let mut controls = Vec::new();

            while let Some(event) = self.take_next() {
                let _ = send_event_while_blocked(sender, event, |_| {
                    controls.extend(control_receiver.try_iter());
                    ControlFlow::Continue(())
                });
            }

            controls
        }
    }

    struct MonitorState {
        watcher: notify::RecommendedWatcher,
        watched_paths: BTreeSet<PathBuf>,
        configuration_file_path: Option<PathBuf>,
        global_gitignore: Option<PathBuf>,
        pending_events: PendingEvents,
    }

    impl MonitorState {
        fn handle_control(&mut self, control: MonitorControl) -> ControlFlow<()> {
            match control {
                MonitorControl::SetWatchedPaths(new_paths, registered) => {
                    for path in &self.watched_paths {
                        let _ = self.watcher.unwatch(path);
                    }
                    self.watched_paths.clear();
                    for path in new_paths {
                        if let Ok(()) = self.watcher.watch(&path, notify::RecursiveMode::Recursive)
                        {
                            self.watched_paths.insert(path);
                        }
                    }
                    let _ = registered.send(());
                }
                MonitorControl::SetConfigurationFile(path) => {
                    if let Some(configuration_file_path) = self.configuration_file_path.take() {
                        let _ = self.watcher.unwatch(&configuration_file_path);
                    }
                    let _ = self
                        .watcher
                        .watch(&path, notify::RecursiveMode::NonRecursive);
                    self.configuration_file_path = Some(path);
                }
                MonitorControl::SetGlobalGitIgnore(path) => {
                    if let Some(global_gitignore) = self.global_gitignore.take() {
                        let _ = self.watcher.unwatch(&global_gitignore);
                    }
                    let _ = self
                        .watcher
                        .watch(&path, notify::RecursiveMode::NonRecursive);
                    self.global_gitignore = Some(path);
                }
                MonitorControl::Shutdown => return ControlFlow::Break(()),
            }

            ControlFlow::Continue(())
        }

        fn is_configuration_event(&self, event: &notify::Event) -> bool {
            [&self.configuration_file_path, &self.global_gitignore]
                .into_iter()
                .flatten()
                .any(|path| event.paths.contains(path))
        }

        fn collect_event(&mut self, event: notify::Event) {
            if self.is_configuration_event(&event) {
                self.pending_events
                    .insert(super::Event::ReloadConfiguration);
            }

            if accept_event(&event) {
                self.pending_events.extend_paths(event.paths);
            }
        }

        fn collect_pending_events(
            &mut self,
            fs_event_receiver: &Receiver<notify::Result<notify::Event>>,
        ) {
            while let Ok(event) = fs_event_receiver.try_recv() {
                if let Ok(event) = event {
                    self.collect_event(event);
                }
            }
        }

        fn send_pending_events(
            &mut self,
            event_sender: &Sender<super::Event>,
            control_receiver: &Receiver<MonitorControl>,
            fs_event_receiver: &Receiver<notify::Result<notify::Event>>,
        ) -> ControlFlow<()> {
            while let Some(event) = self.pending_events.take_next() {
                self.send_event(event_sender, control_receiver, fs_event_receiver, event)?;
            }

            ControlFlow::Continue(())
        }

        fn send_event(
            &mut self,
            event_sender: &Sender<super::Event>,
            control_receiver: &Receiver<MonitorControl>,
            fs_event_receiver: &Receiver<notify::Result<notify::Event>>,
            event: super::Event,
        ) -> ControlFlow<()> {
            send_event_while_blocked(event_sender, event, |event| {
                while let Ok(control) = control_receiver.try_recv() {
                    self.handle_control(control)?;
                }
                self.collect_pending_events(fs_event_receiver);
                self.pending_events.merge_into(event);
                ControlFlow::Continue(())
            })
        }
    }

    pub fn spawn_monitor_thread(
        event_sender: Sender<super::Event>,
    ) -> anyhow::Result<(JoinHandle<()>, Sender<MonitorControl>)> {
        let (control_sender, control_receiver) = crossbeam_channel::bounded(1);
        let (fs_event_sender, fs_event_receiver) = crossbeam_channel::unbounded();
        let watcher_config = notify::Config::default();
        let watcher = notify::RecommendedWatcher::new(fs_event_sender, watcher_config)?;

        let thread_handle = std::thread::Builder::new()
            .name("Monitor Thread".to_string())
            .spawn(move || {
                let mut state = MonitorState {
                    watcher,
                    watched_paths: BTreeSet::new(),
                    configuration_file_path: None,
                    global_gitignore: None,
                    pending_events: PendingEvents::default(),
                };

                debug!("Monitor starts");
                loop {
                    select! {
                        recv(fs_event_receiver) -> event => {
                            if let Ok(Ok(event)) = event
                            {
                                state.collect_event(event);
                            }
                        }
                        recv(control_receiver) -> control => {
                            if let Ok(control) = control
                                && state.handle_control(control).is_break()
                            {
                                break;
                            }
                        }
                    }

                    if state
                        .send_pending_events(&event_sender, &control_receiver, &fs_event_receiver)
                        .is_break()
                    {
                        break;
                    }
                }
                debug!("Monitor shutdowns");
            })?;

        Ok((thread_handle, control_sender))
    }

    fn accept_event(event: &notify::Event) -> bool {
        match &event.kind {
            notify::EventKind::Create(_)
            | notify::EventKind::Remove(_)
            | notify::EventKind::Modify(notify::event::ModifyKind::Name(_)) => (),
            notify::EventKind::Modify(notify::event::ModifyKind::Data(_)) => {
                // If there is no path that ends with ".gitignore" then reject the event
                if !event.paths.iter().any(|path| path.ends_with(".gitignore")) {
                    return false;
                }
            }
            _ => return false,
        }
        true
    }

    pub enum DebouncerControl {
        SetDebounceDuration(Duration),
    }

    pub fn spawn_debouncer_thread(
        input_events: Receiver<super::Event>,
    ) -> anyhow::Result<(
        JoinHandle<()>,
        Sender<DebouncerControl>,
        Receiver<super::Event>,
    )> {
        let (output_event_sender, output_event_receiver) =
            crossbeam_channel::bounded(EVENT_QUEUE_SIZE);
        let (debouncer_control_sender, debouncer_control_receiver) = crossbeam_channel::bounded(1);
        let thread_handle = std::thread::Builder::new()
            .name("Debouncer Thread".to_string())
            .spawn(move || {
                fn process_control(control: &Result<DebouncerControl, crossbeam_channel::RecvError>, debounce_duration: &mut Duration) {
                    if let Ok(DebouncerControl::SetDebounceDuration(new_debounce_duration)) = control {
                        *debounce_duration = *new_debounce_duration;
                    }
                }

                fn send_events(pending_events: &mut PendingEvents, sender: &Sender<super::Event>, control_receiver: &Receiver<DebouncerControl>, debounce_duration: &mut Duration) {
                    for control in pending_events.send_all(sender, control_receiver) {
                        process_control(&Ok(control), debounce_duration);
                    }
                }

                debug!("Debouncer starts");

                let mut debounce_duration = Duration::from_secs(2);
                let mut debounce_at: Option<Instant> = None;
                let mut pending_events = PendingEvents::default();

                loop {
                    if let Some(timeout) = debounce_at.and_then(|debounce_at| debounce_at.checked_duration_since(Instant::now())) {
                        select! {
                            recv(input_events) -> event => {
                                match event {
                                    Ok(super::Event::Shutdown) => {
                                        send_events(&mut pending_events, &output_event_sender, &debouncer_control_receiver, &mut debounce_duration);
                                        let _ = output_event_sender.send(super::Event::Shutdown);
                                        break;
                                    }
                                    Ok(event) => {
                                        pending_events.insert(event);
                                    }
                                    Err(_) => {
                                        send_events(&mut pending_events, &output_event_sender, &debouncer_control_receiver, &mut debounce_duration);
                                        break;
                                    }
                                }
                            }
                            recv(crossbeam_channel::after(timeout)) -> _ => {
                                debounce_at = None;
                                send_events(&mut pending_events, &output_event_sender, &debouncer_control_receiver, &mut debounce_duration);
                            }
                            recv(debouncer_control_receiver) -> control => {
                                process_control(&control, &mut debounce_duration);
                            }
                        }
                    } else {
                        if debounce_at.is_some() {
                            debounce_at = None;
                            send_events(&mut pending_events, &output_event_sender, &debouncer_control_receiver, &mut debounce_duration);
                        }
                        select! {
                            recv(input_events) -> event => {
                                match event {
                                    Ok(super::Event::Shutdown) => {
                                        send_events(&mut pending_events, &output_event_sender, &debouncer_control_receiver, &mut debounce_duration);
                                        let _ = output_event_sender.send(super::Event::Shutdown);
                                        break;
                                    }
                                    Ok(event) => {
                                        // If debounce_duration is too big, it will debounce immediatly.
                                        // This should never happens in practise because we check this value is not too big when validating the config.
                                        debounce_at = Some(Instant::now().checked_add(debounce_duration).unwrap_or(Instant::now()));
                                        pending_events.insert(event);
                                    }
                                    Err(_) => {
                                        send_events(&mut pending_events, &output_event_sender, &debouncer_control_receiver, &mut debounce_duration);
                                        break;
                                    },
                                }
                            }
                            recv(debouncer_control_receiver) -> control => {
                                process_control(&control, &mut debounce_duration);
                            }
                        }
                    }
                }

                debug!("Debouncer shutdowns");
            })?;

        Ok((
            thread_handle,
            debouncer_control_sender,
            output_event_receiver,
        ))
    }

    pub enum TimeMachineControl {
        ResumeMonitoring,
        Shutdown,
    }

    pub fn spawn_timemachine_thread(
        event_sender: Sender<super::Event>,
    ) -> anyhow::Result<(JoinHandle<()>, Sender<TimeMachineControl>)> {
        let (control_sender, control_receiver) = crossbeam_channel::bounded(EVENT_QUEUE_SIZE);
        let thread_handle = std::thread::Builder::new()
            .name("Time Machine Monitoring Thread".to_string())
            .spawn(move || {
                debug!("Time Machine monitoring thread started");
                'outer: for control in &control_receiver {
                    match control {
                        TimeMachineControl::ResumeMonitoring => {
                            const TIMEOUT: Duration = Duration::from_secs(1);
                            debug!("Start monitoring tmutil status");
                            while super::is_time_machine_running_logged() {
                                if let Ok(TimeMachineControl::Shutdown) =
                                    control_receiver.recv_timeout(TIMEOUT)
                                {
                                    break 'outer;
                                }
                            }
                            debug!("Stop monitoring tmutil status");
                            let _ = event_sender.send(super::Event::TimeMachineBackupFinished);
                        }
                        TimeMachineControl::Shutdown => {
                            break;
                        }
                    }
                }
                debug!("Time Machine monitoring thread stopped");
            })?;

        Ok((thread_handle, control_sender))
    }

    #[cfg(test)]
    mod tests {
        use rstest::rstest;
        use std::{collections::BTreeSet, path::PathBuf, thread::JoinHandle, time::Duration};
        use temp_dir_builder::{TempDirectory, TempDirectoryBuilder};

        use crate::commands::monitor::{
            Event,
            monitor_details::{DebouncerControl, MonitorControl},
        };

        #[rstest]
        #[case(notify::Event::default().set_kind(notify::EventKind::Create(notify::event::CreateKind::File)), true)]
        #[case(notify::Event::default().set_kind(notify::EventKind::Remove(notify::event::RemoveKind::File)), true)]
        #[case(notify::Event::default().set_kind(notify::EventKind::Modify(notify::event::ModifyKind::Data(notify::event::DataChange::Content))).add_path(".gitignore".into()), true)]
        #[case(notify::Event::default().set_kind(notify::EventKind::Modify(notify::event::ModifyKind::Data(notify::event::DataChange::Content))).add_path("yop".into()), false)]
        #[case(notify::Event::default().set_kind(notify::EventKind::Modify(notify::event::ModifyKind::Name(notify::event::RenameMode::From))), true)]
        #[case(notify::Event::default().set_kind(notify::EventKind::Access(notify::event::AccessKind::Read)), false)]
        #[case(notify::Event::default().set_kind(notify::EventKind::Other), false)]
        fn test_accept_event(#[case] event: notify::Event, #[case] accepted: bool) {
            let result = super::accept_event(&event);

            assert_eq!(accepted, result);
        }

        fn set_watched_paths(
            control_sender: &crossbeam_channel::Sender<MonitorControl>,
            paths: BTreeSet<PathBuf>,
            timeout: Duration,
        ) -> Result<(), crossbeam_channel::RecvTimeoutError> {
            let (registered_sender, registered_receiver) = crossbeam_channel::bounded(1);

            control_sender
                .send(MonitorControl::SetWatchedPaths(paths, registered_sender))
                .unwrap();

            registered_receiver.recv_timeout(timeout)
        }

        struct WatchedMonitorThread {
            temp_dir: TempDirectory,
            event_receiver: crossbeam_channel::Receiver<Event>,
            thread_handle: JoinHandle<()>,
            control_sender: crossbeam_channel::Sender<MonitorControl>,
        }

        fn spawn_monitor_thread_watching_a_temp_dir() -> WatchedMonitorThread {
            let temp_dir = TempDirectoryBuilder::default().build().unwrap();
            let temp_dir_path = temp_dir.to_path_buf();
            let (event_sender, event_receiver) = crossbeam_channel::bounded(1);
            let (thread_handle, control_sender) =
                super::spawn_monitor_thread(event_sender).unwrap();

            set_watched_paths(
                &control_sender,
                BTreeSet::from([temp_dir_path.clone()]),
                Duration::from_secs(10),
            )
            .unwrap();

            WatchedMonitorThread {
                temp_dir,
                event_receiver,
                thread_handle,
                control_sender,
            }
        }

        fn write_files(temp_dir: &TempDirectory, prefix: &str, count: usize) -> BTreeSet<PathBuf> {
            let mut additions = temp_dir.additions();
            let keys: Vec<_> = (0..count)
                .map(|index| additions.add_empty_file(format!("{prefix}{index}")))
                .collect();
            additions.build().unwrap();

            keys.iter().map(|key| additions.path_of(key)).collect()
        }

        #[test]
        fn test_spawn_monitor_thread_handles_a_control_while_the_event_channel_is_full() {
            let WatchedMonitorThread {
                temp_dir,
                event_receiver,
                thread_handle,
                control_sender,
            } = spawn_monitor_thread_watching_a_temp_dir();

            write_files(&temp_dir, "filler", 8);

            assert!(
                crate::commands::tests::poll_until(
                    Duration::from_secs(10),
                    Duration::from_millis(10),
                    || event_receiver.is_full()
                ),
                "the watcher never filled the event channel, so the monitor thread never blocked"
            );

            write_files(&temp_dir, "blocked", 8);
            std::thread::sleep(Duration::from_millis(500));

            let registered =
                set_watched_paths(&control_sender, BTreeSet::new(), Duration::from_secs(5));

            drop(event_receiver);
            let _ = control_sender.send(MonitorControl::Shutdown);
            thread_handle.join().unwrap();

            assert!(
                registered.is_ok(),
                "the monitor thread never acknowledged the control because it stayed blocked \
                 sending an event, so a caller waiting for that acknowledgement deadlocks"
            );
        }

        #[test]
        fn test_spawn_monitor_thread_handles_a_control_while_the_watcher_queue_is_full() {
            let WatchedMonitorThread {
                temp_dir,
                event_receiver,
                thread_handle,
                control_sender,
            } = spawn_monitor_thread_watching_a_temp_dir();

            write_files(&temp_dir, "filler", super::EVENT_QUEUE_SIZE * 4);
            std::thread::sleep(Duration::from_secs(2));

            assert!(
                set_watched_paths(&control_sender, BTreeSet::new(), Duration::from_secs(10))
                    .is_ok(),
                "the monitor thread never acknowledged the control: unwatch joins the watcher \
                 thread, which is blocked sending into the queue only the monitor thread drains"
            );

            drop(event_receiver);
            let _ = control_sender.send(MonitorControl::Shutdown);
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_monitor_thread_merges_the_events_it_cannot_send_yet() {
            const FILE_COUNT: usize = super::EVENT_QUEUE_SIZE * 4;

            let (unused_fs_event_sender, _unused_fs_event_receiver) =
                crossbeam_channel::unbounded();
            let watcher = <notify::RecommendedWatcher as notify::Watcher>::new(
                unused_fs_event_sender,
                notify::Config::default(),
            )
            .unwrap();
            let mut state = super::MonitorState {
                watcher,
                watched_paths: BTreeSet::new(),
                configuration_file_path: None,
                global_gitignore: None,
                pending_events: super::PendingEvents::default(),
            };

            let (event_sender, event_receiver) = crossbeam_channel::bounded(1);
            event_sender.send(Event::ReloadConfiguration).unwrap();
            let (_control_sender, control_receiver) = crossbeam_channel::bounded(1);
            let (fs_event_sender, fs_event_receiver) = crossbeam_channel::unbounded();

            let expected_paths: BTreeSet<PathBuf> = (0..FILE_COUNT)
                .map(|index| PathBuf::from(format!("/filler{index}")))
                .collect();
            for path in &expected_paths {
                fs_event_sender
                    .send(Ok(notify::Event::new(notify::EventKind::Create(
                        notify::event::CreateKind::File,
                    ))
                    .add_path(path.clone())))
                    .unwrap();
            }

            let thread_handle = std::thread::spawn(move || {
                if let Ok(Ok(event)) = fs_event_receiver.recv() {
                    state.collect_event(event);
                }
                let _ =
                    state.send_pending_events(&event_sender, &control_receiver, &fs_event_receiver);
            });

            std::thread::sleep(super::SEND_TIMEOUT * 10);

            let mut event_count = 0;
            let mut received_paths = BTreeSet::new();
            while let Ok(event) = event_receiver.recv() {
                event_count += 1;
                if let Event::ScanPaths(paths) = event {
                    received_paths.extend(paths);
                }
            }

            thread_handle.join().unwrap();

            assert!(
                expected_paths.is_subset(&received_paths),
                "merging the pending events lost some of the changed paths"
            );
            assert!(
                event_count <= 4,
                "the monitor thread queued one event per watcher notification ({event_count} \
                 events for {FILE_COUNT} changed paths) instead of merging the paths it could \
                 not send yet, so the backlog grows without bound and is replayed one event at \
                 a time"
            );
        }

        #[test]
        fn test_spawn_debouncer_thread_shutdown() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, _control_sender, output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();

            input_sender.send(Event::Shutdown).unwrap();
            let output_event = output_receiver.recv().unwrap();
            assert_eq!(Event::Shutdown, output_event);
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_debouncer_thread_input_dropped() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, _control_sender, _output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();
            drop(input_sender);
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_debouncer_thread_input_dropped_during_debounce() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, control_sender, _output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();
            control_sender
                .send(DebouncerControl::SetDebounceDuration(Duration::from_secs(
                    2,
                )))
                .unwrap();
            input_sender.send(Event::ReloadConfiguration).unwrap();
            drop(input_sender);
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_debouncer_thread_control_during_debounce() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, control_sender, _output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();
            control_sender
                .send(DebouncerControl::SetDebounceDuration(Duration::from_secs(
                    2,
                )))
                .unwrap();
            input_sender.send(Event::ReloadConfiguration).unwrap();
            control_sender
                .send(DebouncerControl::SetDebounceDuration(Duration::from_secs(
                    2,
                )))
                .unwrap();
            input_sender.send(Event::Shutdown).unwrap();
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_debouncer_thread_handles_a_control_while_the_output_queue_is_full() {
            let (input_sender, input_receiver) =
                crossbeam_channel::bounded(super::EVENT_QUEUE_SIZE);
            let (thread_handle, control_sender, output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();

            control_sender
                .send(DebouncerControl::SetDebounceDuration(
                    Duration::from_millis(1),
                ))
                .unwrap();

            let mut index = 0;
            let filled = crate::commands::tests::poll_until(
                Duration::from_secs(30),
                Duration::from_millis(2),
                || {
                    if output_receiver.is_full() {
                        return true;
                    }
                    input_sender
                        .send(Event::ScanPaths(BTreeSet::from([PathBuf::from(format!(
                            "/filler{index}"
                        ))])))
                        .unwrap();
                    index += 1;
                    false
                },
            );
            assert!(
                filled,
                "the debouncer never filled the output queue, so it never blocked sending"
            );

            input_sender.send(Event::ReloadConfiguration).unwrap();
            input_sender
                .send(Event::ScanPaths(BTreeSet::from([PathBuf::from(
                    "/blocked",
                )])))
                .unwrap();
            std::thread::sleep(Duration::from_millis(200));

            let first = control_sender.send_timeout(
                DebouncerControl::SetDebounceDuration(Duration::from_millis(2)),
                Duration::from_secs(5),
            );
            let second = control_sender.send_timeout(
                DebouncerControl::SetDebounceDuration(Duration::from_millis(3)),
                Duration::from_secs(5),
            );

            drop(output_receiver);
            let _ = input_sender.send(Event::Shutdown);
            thread_handle.join().unwrap();

            assert!(first.is_ok(), "the first control was refused: {first:?}");
            assert!(
                second.is_ok(),
                "the debouncer never drained its control channel while blocked sending into the \
                 full output queue, so a caller setting the debounce duration deadlocks with it"
            );
        }

        #[test]
        fn test_spawn_debouncer_thread_reload_event_is_debounced() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, control_sender, output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();
            let debounce_duration = Duration::from_millis(250);
            control_sender
                .send(DebouncerControl::SetDebounceDuration(debounce_duration))
                .unwrap();
            input_sender.send(Event::ReloadConfiguration).unwrap();
            input_sender.send(Event::ReloadConfiguration).unwrap();
            // Sleep enough to ensure the debouncer releases events
            std::thread::sleep(debounce_duration);
            let output_event = output_receiver.recv().unwrap();
            assert_eq!(Event::ReloadConfiguration, output_event);
            assert!(output_receiver.recv_timeout(debounce_duration).is_err());
            input_sender.send(Event::Shutdown).unwrap();
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_debouncer_thread_scan_paths_are_merged() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, control_sender, output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();
            let debounce_duration = Duration::from_millis(250);
            control_sender
                .send(DebouncerControl::SetDebounceDuration(debounce_duration))
                .unwrap();
            input_sender
                .send(Event::ScanPaths(BTreeSet::from([PathBuf::from("/a")])))
                .unwrap();
            input_sender
                .send(Event::ScanPaths(BTreeSet::from([PathBuf::from("/b")])))
                .unwrap();
            std::thread::sleep(debounce_duration);
            let output_event = output_receiver.recv().unwrap();
            assert_eq!(
                Event::ScanPaths(BTreeSet::from([PathBuf::from("/a"), PathBuf::from("/b")])),
                output_event
            );
            assert!(output_receiver.recv_timeout(debounce_duration).is_err());
            input_sender.send(Event::Shutdown).unwrap();
            thread_handle.join().unwrap();
        }

        #[test]
        fn test_spawn_debouncer_thread_reload_event_is_debounced_early_shutdown() {
            let (input_sender, input_receiver) = crossbeam_channel::bounded(4);
            let (thread_handle, control_sender, output_receiver) =
                super::spawn_debouncer_thread(input_receiver).unwrap();
            let debounce_duration = Duration::from_millis(250);
            control_sender
                .send(DebouncerControl::SetDebounceDuration(debounce_duration))
                .unwrap();
            input_sender.send(Event::ReloadConfiguration).unwrap();
            input_sender.send(Event::ReloadConfiguration).unwrap();
            input_sender.send(Event::Shutdown).unwrap();
            let reload_event = output_receiver.recv().unwrap();
            let shutdown_event = output_receiver.recv().unwrap();
            thread_handle.join().unwrap();
            assert_eq!(Event::ReloadConfiguration, reload_event);
            assert_eq!(Event::Shutdown, shutdown_event);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
        time::Duration,
    };

    use rstest::rstest;
    use serial_test::serial;
    use temp_dir_builder::{TempDirectory, TempDirectoryBuilder};

    use crate::{cache::Cache, commands::tests::run_git, json::save_json_file};

    fn rescan(
        cache: &mut Cache,
        main_path: &Path,
        changed_paths: BTreeSet<PathBuf>,
    ) -> BTreeSet<PathBuf> {
        let mut config = crate::commands::tests::create_config(main_path);
        let mut whitelist = super::Whitelist::new(&config.whitelist_patterns).unwrap();
        let mut monitor = super::Monitor::new().unwrap();
        let config_file_path = main_path.with_file_name("config.json");
        let mut context = super::HandleEventContext {
            config: &mut config,
            config_file_path: &config_file_path,
            whitelist: &mut whitelist,
            monitor: &mut monitor,
            cache,
            dry_run: false,
            details: false,
            is_timemachine_running: false,
        };

        let _ = super::handle_event(&mut context, super::Event::ScanPaths(changed_paths)).unwrap();

        let cached_paths = cached_paths(cache);

        crate::commands::tests::send_sigint();
        drop(monitor);

        cached_paths
    }

    #[test]
    #[serial]
    fn test_set_watched_paths_registers_the_watch_before_returning() {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let mut monitor = super::Monitor::new().unwrap();

        monitor.set_debounce_duration(Duration::from_millis(100));
        monitor.set_watched_paths(&BTreeSet::from([temp_dir.to_path_buf()]));

        let mut additions = temp_dir.additions();
        let created = additions.add_empty_file("created");
        additions.build().unwrap();

        let created_path = additions.path_of(&created);

        // Read the channel directly instead of calling get_event because it blocks without a timeout, so
        // a regression would hang the suite instead of failing it.
        let event = monitor
            .event_receiver_final
            .recv_timeout(Duration::from_secs(10));

        crate::commands::tests::send_sigint();
        drop(monitor);

        match event {
            Ok(super::Event::ScanPaths(paths)) => assert!(
                paths.contains(&created_path),
                "the watcher reported an event, but not for the created path: {paths:?}"
            ),
            other => panic!(
                "a path created right after set_watched_paths returned was not reported, so the \
                 watch was not registered yet when it returned: {other:?}"
            ),
        }
    }

    #[test]
    #[serial]
    fn test_dropping_the_monitor_returns_when_the_event_queue_is_full() {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let mut monitor = super::Monitor::new().unwrap();

        monitor.set_debounce_duration(Duration::from_millis(1));
        monitor.set_watched_paths(&BTreeSet::from([temp_dir.to_path_buf()]));

        let mut index = 0;
        let filled =
            crate::commands::tests::poll_until(Duration::from_secs(30), Duration::ZERO, || {
                if monitor.event_receiver_final.is_full() {
                    return true;
                }
                let mut additions = temp_dir.additions();
                additions.add_empty_file(format!("file{index}"));
                additions.build().unwrap();
                index += 1;
                false
            });
        assert!(
            filled,
            "the watcher never filled the event queue, so the debouncer never blocked"
        );

        crate::commands::tests::send_sigint();

        let (dropped_sender, dropped_receiver) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            drop(monitor);
            let _ = dropped_sender.send(());
        });

        assert!(
            dropped_receiver
                .recv_timeout(Duration::from_secs(30))
                .is_ok(),
            "dropping the monitor never returned: it joins the debouncer while it is blocked \
             sending into the full event queue, and it stopped draining that queue"
        );
    }

    #[test]
    #[serial]
    fn test_the_event_loop_returns_the_error_it_failed_on() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let repository_path = temp_dir.join("repository");

        crate::commands::tests::init_git_repository(&repository_path);

        let mut additions = temp_dir.additions();
        let repository = additions.add_directory("repository");
        additions.in_directory(&repository, |additions| {
            additions.add_text_file(".gitignore", "ignored\n");
            additions.add_empty_file("ignored");
        });
        additions.build().unwrap();

        let config_file_path = temp_dir.join("config.json");
        let config = crate::commands::tests::create_config(&repository_path);
        save_json_file(&config_file_path, &config).unwrap();

        let mut additions = temp_dir.additions();
        let cache_directory = additions.add_directory("cache");
        additions.build().unwrap();

        let cache_directory_path = additions.path_of(&cache_directory);
        let cache_file_path = cache_directory_path.join("cache.db");
        let mut cache = Cache::open_or_create(&cache_file_path).unwrap();

        std::fs::set_permissions(&cache_file_path, PermissionsExt::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&cache_directory_path, PermissionsExt::from_mode(0o555)).unwrap();

        let (done_sender, done_receiver) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let result = super::execute(&config_file_path, None, &mut cache, false, false);
            let _ = done_sender.send(format!("{result:?}"));
        });

        let finished = done_receiver.recv_timeout(Duration::from_secs(15));

        crate::commands::tests::send_sigint();
        std::fs::set_permissions(&cache_directory_path, PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&cache_file_path, PermissionsExt::from_mode(0o644)).unwrap();

        let finished = finished.expect(
            "monitoring never returned after the scan failed: dropping the monitor joins the \
             signals thread, which stays blocked until a signal arrives",
        );
        assert!(
            finished.contains("readonly"),
            "unexpected outcome: {finished}"
        );
    }

    fn test_iterations(default: usize) -> usize {
        match std::env::var("TMIGNORE_RS_TEST_ITERATIONS") {
            Ok(value) => value.parse().unwrap_or_else(|error| {
                panic!("TMIGNORE_RS_TEST_ITERATIONS='{value}' is not a valid usize: {error}")
            }),
            Err(_) => default,
        }
    }

    fn commit_all(repository_path: &Path, message: &str) {
        run_git(&["-C", repository_path.to_str().unwrap(), "add", "-A"]);
        run_git(&[
            "-C",
            repository_path.to_str().unwrap(),
            "-c",
            "user.email=a@b.c",
            "-c",
            "user.name=a",
            "commit",
            "-q",
            "-m",
            message,
        ]);
    }

    fn create_main_repository(gitignore: &str) -> (TempDirectory, PathBuf) {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let main_path = temp_dir.join("main");

        crate::commands::tests::init_git_repository(&main_path);

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", gitignore);
        additions.build().unwrap();

        commit_all(&main_path, "init main repository");

        (temp_dir, main_path)
    }

    fn cached_paths(cache: &Cache) -> BTreeSet<PathBuf> {
        cache.paths().unwrap().into_iter().collect()
    }

    fn full_scan(cache: &mut Cache, main_path: &Path) -> BTreeSet<PathBuf> {
        let config = crate::commands::tests::create_config(main_path);

        super::super::run::execute(&config, cache, false, false).unwrap();

        cached_paths(cache)
    }

    #[rstest]
    #[case::not_gitignored("ignored_in_main\n\n")]
    #[case::gitignored("ignored_in_main\nsubmodule/\n")]
    #[serial]
    fn test_rescan_main_repository_does_not_remove_submodule_exclusions(
        #[case] main_gitignore_after: &str,
    ) {
        let (temp_dir, main_path) = create_main_repository("ignored_in_main\n");
        let sub_source_path = main_path.with_file_name("sub_source");

        crate::commands::tests::init_git_repository(&sub_source_path);

        let mut additions = temp_dir.additions();
        additions.add_text_file("sub_source/.gitignore", "ignored_in_sub\n");
        additions.build().unwrap();

        commit_all(&sub_source_path, "init submodule source");

        run_git(&[
            "-c",
            "protocol.file.allow=always",
            "-C",
            main_path.to_str().unwrap(),
            "submodule",
            "add",
            "-q",
            sub_source_path.to_str().unwrap(),
            "submodule",
        ]);
        commit_all(&main_path, "add submodule");

        let mut additions = temp_dir.additions();
        let submodule_ignored = additions.add_empty_file("main/submodule/ignored_in_sub");
        let main_ignored = additions.add_empty_file("main/ignored_in_main");
        additions.build().unwrap();

        let submodule_ignored_path = additions.path_of(&submodule_ignored);
        let main_ignored_path = additions.path_of(&main_ignored);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);

        assert!(
            cached_paths.contains(&submodule_ignored_path),
            "the initial scan should have excluded the submodule's ignored file"
        );
        assert!(cached_paths.contains(&main_ignored_path));

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", main_gitignore_after);
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert!(
            cached_paths.contains(&submodule_ignored_path),
            "rescanning the main repository must not remove the submodule's exclusions, whether \
             or not the submodule's directory is itself gitignored"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_main_repository_does_not_remove_nested_worktree_exclusions() {
        let (temp_dir, main_path) = create_main_repository("ignored_in_main\n");

        run_git(&["-C", main_path.to_str().unwrap(), "branch", "feature"]);
        run_git(&[
            "-C",
            main_path.to_str().unwrap(),
            "worktree",
            "add",
            "-q",
            "nested_worktree",
            "feature",
        ]);

        let worktree_path = main_path.join("nested_worktree");

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/nested_worktree/.gitignore", "ignored_in_worktree\n");
        additions.build().unwrap();

        commit_all(&worktree_path, "add gitignore in worktree");

        let mut additions = temp_dir.additions();
        let worktree_ignored = additions.add_empty_file("main/nested_worktree/ignored_in_worktree");
        let main_ignored = additions.add_empty_file("main/ignored_in_main");
        additions.build().unwrap();

        let worktree_ignored_path = additions.path_of(&worktree_ignored);
        let main_ignored_path = additions.path_of(&main_ignored);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);

        assert!(
            cached_paths.contains(&worktree_ignored_path),
            "the initial scan should have excluded the worktree's ignored file"
        );
        assert!(cached_paths.contains(&main_ignored_path));

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "ignored_in_main\n\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert!(
            cached_paths.contains(&worktree_ignored_path),
            "rescanning the main repository must not remove the nested worktree's exclusions"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_adds_and_removes_exclusions_in_the_same_scan() {
        let (temp_dir, main_path) = create_main_repository("a\nb\n");

        let mut additions = temp_dir.additions();
        let a = additions.add_empty_file("main/a");
        let b = additions.add_empty_file("main/b");
        additions.build().unwrap();

        let a_path = additions.path_of(&a);
        let b_path = additions.path_of(&b);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);

        assert!(cached_paths.contains(&a_path));
        assert!(cached_paths.contains(&b_path));

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "b\nc\n");
        let c = additions.add_empty_file("main/c");
        additions.build().unwrap();

        let c_path = additions.path_of(&c);

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert!(
            !cached_paths.contains(&a_path),
            "'a' is no longer gitignored, it must be removed from the cache"
        );
        assert!(
            cached_paths.contains(&b_path),
            "'b' is still gitignored, it must remain in the cache"
        );
        assert!(
            cached_paths.contains(&c_path),
            "'c' became gitignored, it must be added to the cache"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_excludes_a_new_ignored_file_in_a_not_collapsed_directory() {
        let (temp_dir, main_path) = create_main_repository("*.log\n");

        let mut additions = temp_dir.additions();
        additions.add_empty_file("main/src/main.rs");
        additions.build().unwrap();

        commit_all(&main_path, "add tracked file");

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert!(
            cached_paths.is_empty(),
            "the repository has nothing ignored yet"
        );

        let mut additions = temp_dir.additions();
        let new_log = additions.add_empty_file("main/src/new.log");
        additions.build().unwrap();

        let new_log_path = additions.path_of(&new_log);

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([new_log_path.clone()]),
        );

        assert_eq!(
            cached_paths,
            BTreeSet::from([new_log_path]),
            "'src' holds a tracked file so git does not collapse it: the new ignored file is a \
             new entry of git ls-files and no cached exclusion covers it, so it must be excluded"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_excludes_a_new_ignored_file_changed_through_a_symlink() {
        let (temp_dir, main_path) = create_main_repository("*.log\n");
        let link_path = temp_dir.join("link_to_main");
        let mut cache = Cache::open_in_memory().unwrap();

        std::os::unix::fs::symlink(&main_path, &link_path).unwrap();
        full_scan(&mut cache, &main_path);
        std::fs::write(main_path.join("new.log"), "").unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([link_path.join("new.log")]),
        );

        assert_eq!(
            cached_paths,
            BTreeSet::from([main_path.join("new.log")]),
            "the changed path is spelled through a symlink to the repository, so it must be \
             resolved to its real path before it is compared with the search directories"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_excludes_a_new_wholly_ignored_directory() {
        let (temp_dir, main_path) = create_main_repository("node_modules/\n");

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert!(cached_paths.is_empty(), "'node_modules' does not exist yet");

        let mut additions = temp_dir.additions();
        let node_modules = additions.add_directory("main/node_modules");
        additions.in_directory(&node_modules, |additions| {
            additions.add_empty_file("a.js");
            additions.add_empty_file("b.js");
        });
        additions.build().unwrap();

        let node_modules_path = additions.path_of(&node_modules);

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([
                node_modules_path.clone(),
                node_modules_path.join("a.js"),
                node_modules_path.join("b.js"),
            ]),
        );

        assert_eq!(
            cached_paths,
            BTreeSet::from([node_modules_path]),
            "every path an install creates is ignored and exists, but no cached exclusion \
             covers them, so the new directory must be excluded"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_removes_a_directory_exclusion_when_a_non_ignored_file_appears_in_it() {
        let (temp_dir, main_path) = create_main_repository("*.log\n");

        let mut additions = temp_dir.additions();
        let big_dir = additions.add_directory("main/big_dir");
        additions.in_directory(&big_dir, |additions| {
            additions.add_empty_file("a.log");
            additions.add_empty_file("b.log");
        });
        additions.build().unwrap();

        let big_dir_path = additions.path_of(&big_dir);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert!(
            cached_paths.contains(&big_dir_path),
            "the initial scan should have excluded the wholly ignored directory"
        );

        let mut additions = temp_dir.additions();
        let kept = additions.add_empty_file("main/big_dir/keep.txt");
        additions.build().unwrap();

        let kept_path = additions.path_of(&kept);

        let cached_paths = rescan(&mut cache, &main_path, BTreeSet::from([kept_path]));

        assert_eq!(
            cached_paths,
            BTreeSet::from([big_dir_path.join("a.log"), big_dir_path.join("b.log")]),
            "the directory is no longer wholly ignored so git stopped collapsing it: its \
             exclusion must be removed, otherwise the new file is left out of the backup, \
             and the exclusions of the ignored files it contains must be kept"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_excludes_again_a_file_replaced_at_the_same_path() {
        let (temp_dir, a, ..) = crate::commands::tests::create_repository(None);
        let mut cache = Cache::open_in_memory().unwrap();
        let a_path = temp_dir.path_of(&a);

        full_scan(&mut cache, temp_dir.path());
        crate::commands::tests::replace_excluded_file(&a_path);
        rescan(
            &mut cache,
            temp_dir.path(),
            BTreeSet::from([a_path.clone()]),
        );

        assert!(
            crate::timemachine::tests::is_excluded_from_time_machine(&a_path),
            "the cache still lists the path of the replaced file, so the rescan finds nothing to \
             add or remove, but the new file must be excluded"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_main_repository_removes_the_exclusion_it_created_for_a_nested_repository() {
        let (temp_dir, main_path) = create_main_repository("ignored_in_main\n");

        let nested_path = main_path.join("nested");
        crate::commands::tests::init_git_repository(&nested_path);

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/nested/.gitignore", "ignored_in_nested\n");
        additions.build().unwrap();

        commit_all(&nested_path, "init nested repository");

        let mut additions = temp_dir.additions();
        let nested_ignored = additions.add_empty_file("main/nested/ignored_in_nested");
        let main_ignored = additions.add_empty_file("main/ignored_in_main");
        additions.build().unwrap();

        let main_ignored_path = additions.path_of(&main_ignored);
        let nested_ignored_path = additions.path_of(&nested_ignored);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert_eq!(
            cached_paths,
            BTreeSet::from([main_ignored_path.clone(), nested_ignored_path.clone()]),
            "the initial scan should have excluded the ignored file of each repository"
        );

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "ignored_in_main\nnested/\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert_eq!(
            cached_paths,
            BTreeSet::from([main_ignored_path.clone(), nested_path.clone()]),
            "the main repository now gitignores the nested repository, so it must exclude it and \
             drop the exclusion of the nested repository it now covers, as a full scan does"
        );

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "ignored_in_main\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert_eq!(
            cached_paths,
            BTreeSet::from([main_ignored_path, nested_ignored_path]),
            "the main repository created the exclusion of the nested repository and no longer \
             gitignores it, so rescanning the main repository must remove it and scan the nested \
             repository it no longer covers, as a full scan does"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_skips_a_nested_repository_the_cache_already_excludes() {
        let (temp_dir, main_path) = create_main_repository("nested/\n");
        let nested_path = main_path.join("nested");

        crate::commands::tests::init_git_repository(&nested_path);

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/nested/.gitignore", "build/\n");
        additions.add_empty_file("main/nested/build/artifact");
        let kept = additions.add_empty_file("main/nested/kept");
        additions.build().unwrap();

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert_eq!(cached_paths, BTreeSet::from([nested_path.clone()]));

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([additions.path_of(&kept)]),
        );

        assert_eq!(
            cached_paths,
            BTreeSet::from([nested_path]),
            "the main repository already excludes the whole nested repository, so the exclusions \
             of the nested repository are redundant and a full scan does not create them"
        );
    }

    #[test]
    #[serial]
    fn test_rescan_removes_an_exclusion_after_a_repository_appears_under_it() {
        let (temp_dir, main_path) = create_main_repository("vendor/thing\n");

        let mut additions = temp_dir.additions();
        let thing = additions.add_directory("main/vendor/thing");
        additions.in_directory(&thing, |additions| {
            additions.add_empty_file("file");
        });
        additions.build().unwrap();

        let thing_path = additions.path_of(&thing);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert!(
            cached_paths.contains(&thing_path),
            "the initial scan should have excluded the ignored directory"
        );

        crate::commands::tests::init_git_repository(main_path.join("vendor"));

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert!(
            !cached_paths.contains(&thing_path),
            "the main repository created this exclusion and no longer gitignores it, so \
             rescanning the main repository must remove it even though a repository has since \
             appeared between it and the main repository"
        );
    }

    #[test]
    #[serial]
    fn test_a_cache_written_before_the_repository_was_recorded_is_usable_after_a_full_scan() {
        let (temp_dir, main_path) = create_main_repository("a\nbig_dir\n");

        let mut additions = temp_dir.additions();
        let a = additions.add_empty_file("main/a");
        let big_dir = additions.add_directory("main/big_dir");
        additions.in_directory(&big_dir, |additions| {
            additions.add_empty_file("b");
        });
        additions.build().unwrap();

        let a_path = additions.path_of(&a);
        let big_dir_path = additions.path_of(&big_dir);

        let cache_file_path = temp_dir.join("cache.db");
        crate::cache::tests::write_version_1_cache(
            &cache_file_path,
            &[
                a_path.clone(),
                PathBuf::from(format!("{}/", big_dir_path.display())),
            ],
        );
        let mut cache = Cache::open(&cache_file_path).unwrap();

        assert!(
            cache.paths_created_by(&main_path).unwrap().is_empty(),
            "the migrated exclusions have no owner yet"
        );

        full_scan(&mut cache, &main_path);

        let mut owned = cache.paths_created_by(&main_path).unwrap();
        owned.sort_unstable();
        assert_eq!(
            vec![a_path.clone(), big_dir_path.clone()],
            owned,
            "the full scan must re-attribute every exclusion to the repository that produced it"
        );

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "big_dir\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert_eq!(
            BTreeSet::from([big_dir_path]),
            cached_paths,
            "'a' is no longer gitignored so the rescan must remove it, which it can only do now \
             that the migrated rows carry an owner"
        );
    }

    fn assert_rescan_preserves_exclusions(
        temp_dir: &TempDirectory,
        main: impl AsRef<Path>,
        directory: impl AsRef<Path>,
        count: usize,
    ) {
        let main = main.as_ref();
        let directory = directory.as_ref();
        let main_path = temp_dir.join(main);
        let mut additions = temp_dir.additions();
        let ignored: Vec<_> = (0..count)
            .map(|index| additions.add_empty_file(directory.join(format!("file_{index}.ignored"))))
            .collect();
        additions.build().unwrap();

        let ignored_paths: BTreeSet<_> = ignored.iter().map(|key| additions.path_of(key)).collect();

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        for path in &ignored_paths {
            assert!(
                cached_paths.contains(path),
                "the initial scan should have excluded every ignored file"
            );
        }
        assert_eq!(cached_paths.len(), ignored_paths.len());

        let mut additions = temp_dir.additions();
        additions.add_text_file(main.join(".gitignore"), "*.ignored\n\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        for path in &ignored_paths {
            assert!(
                cached_paths.contains(path),
                "rescanning must not drop cached exclusions when many paths are cached"
            );
        }
        assert_eq!(cached_paths.len(), ignored_paths.len());
    }

    #[test]
    #[serial]
    fn test_rescan_large_ignored_tree_preserves_exclusions() {
        let (temp_dir, _main_path) = create_main_repository("*.ignored\n");

        assert_rescan_preserves_exclusions(&temp_dir, "main", "main", 1000);
    }

    #[test]
    #[serial]
    #[ignore = "large-scale scenario kept for stress-testing and manual profiling; run explicitly with `cargo test -- --ignored`"]
    fn test_rescan_large_ignored_tree_preserves_exclusions_at_scale() {
        let (temp_dir, main_path) = create_main_repository("*.ignored\n");

        let mut additions = temp_dir.additions();
        let deep = additions.add_directory("main/a/b/c");
        additions.in_directory(&deep, |additions| {
            additions.add_empty_file(".keep");
        });
        additions.build().unwrap();

        commit_all(&main_path, "add deep sentinel");

        assert_rescan_preserves_exclusions(
            &temp_dir,
            "main",
            "main/a/b/c",
            test_iterations(100_000),
        );
    }

    #[test]
    #[serial]
    #[ignore = "kept for stress-testing and manual profiling; run explicitly with `cargo test -- --ignored`"]
    fn test_rescan_huge_ignored_tree_with_no_nested_repositories() {
        let (temp_dir, main_path) = create_main_repository("big_dir\n");

        let mut additions = temp_dir.additions();
        let big_dir_key = additions.add_directory("main/big_dir");
        let iterations = test_iterations(200_000);
        additions.in_directory(&big_dir_key, |additions| {
            for index in 0..iterations {
                additions.add_empty_file(format!("file_{index}"));
            }
        });
        additions.build().unwrap();

        let big_dir = additions.path_of(&big_dir_key);

        let mut cache = Cache::open_in_memory().unwrap();
        let cached_paths = full_scan(&mut cache, &main_path);
        assert_eq!(
            cached_paths,
            BTreeSet::from([big_dir.clone()]),
            "git ls-files --directory collapses a wholly-ignored directory into one entry"
        );

        let mut additions = temp_dir.additions();
        additions.add_text_file("main/.gitignore", "big_dir\n\n");
        additions.build().unwrap();

        let cached_paths = rescan(
            &mut cache,
            &main_path,
            BTreeSet::from([main_path.join(".gitignore")]),
        );

        assert_eq!(cached_paths, BTreeSet::from([big_dir]));
    }

    #[test]
    fn test_find_repositories_to_scan() {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let repository_path = temp_dir.join("repository");
        let outside_path = temp_dir.join("outside");

        crate::commands::tests::init_git_repository(&repository_path);
        crate::commands::tests::init_git_repository(&outside_path);
        let mut additions = temp_dir.additions();
        let repository = additions.add_directory("repository");
        let (target, logs, kept, source, new_log) =
            additions.in_directory(&repository, |additions| {
                additions.add_text_file(".gitignore", "target\n*.log\n");
                let target = additions.add_directory("target/debug");
                additions.add_empty_file("target/debug/binary");
                let logs = additions.add_directory("logs");
                additions.add_empty_file("logs/a.log");
                let kept = additions.add_empty_file("logs/keep.txt");
                let source = additions.add_directory("src");
                additions.add_empty_file("src/main.rs");
                let new_log = additions.add_empty_file("new.log");

                (target, logs, kept, source, new_log)
            });
        additions.add_empty_file("outside/file");
        additions.build().unwrap();

        let target_path = temp_dir.path_of(&target);
        let logs_path = temp_dir.path_of(&logs);
        let kept_path = temp_dir.path_of(&kept);
        let source_path = temp_dir.path_of(&source);
        let new_log_path = temp_dir.path_of(&new_log);

        let config = crate::commands::tests::create_config(&repository_path);
        let mut cache = Cache::open_in_memory().unwrap();
        cache
            .reset(
                [repository_path.join("target"), repository_path.join("logs")]
                    .map(|path| crate::diff::Exclusion::new(path, repository_path.clone())),
            )
            .unwrap();

        let scan = |paths: [PathBuf; 1]| {
            super::find_repositories_to_scan(&BTreeSet::from(paths), &config, &cache)
                .unwrap()
                .into_keys()
                .collect::<BTreeSet<_>>()
        };
        let scanned = BTreeSet::from([repository_path.clone()]);

        assert_eq!(scanned, scan([source_path.join("main.rs")]));

        assert!(
            scan([target_path.join("binary")]).is_empty(),
            "an ignored path a cached exclusion already covers cannot change what the scan of \
             the repository reports"
        );

        assert!(
            scan([logs_path.join("a.log")]).is_empty(),
            "a directory wholly ignored stays collapsed when another ignored file changes in it"
        );

        assert_eq!(
            scanned,
            scan([new_log_path]),
            "no cached exclusion covers this ignored path, so it is a new entry of git ls-files \
             and a new exclusion to add"
        );

        assert_eq!(
            scanned,
            scan([kept_path.clone()]),
            "a path that is not ignored stops the collapsing of its directory, so the exclusion \
             of that directory must be recomputed"
        );

        assert!(
            scan([target_path.join("deleted_binary")]).is_empty(),
            "the exclusion covering this path is still there, so deleting a path under it cannot \
             change what the scan of the repository reports"
        );

        assert_eq!(
            scanned,
            scan([repository_path.join("target")]),
            "the deleted path is itself the cached exclusion: nothing covers it any more, so it \
             is an exclusion to remove"
        );

        assert!(
            scan([outside_path.join("file")]).is_empty(),
            "a repository outside the search directories must not be scanned"
        );

        let changed_paths = [logs_path.join("a.log"), kept_path];
        let paths = BTreeSet::from(changed_paths.clone());
        let repositories = super::find_repositories_to_scan(&paths, &config, &cache).unwrap();
        assert_eq!(
            scanned,
            repositories.keys().cloned().collect::<BTreeSet<_>>(),
            "a single path that is not ignored is enough to scan the repository"
        );
        assert_eq!(
            changed_paths
                .iter()
                .map(PathBuf::as_path)
                .collect::<Vec<_>>(),
            repositories[&repository_path],
            "the repository keeps every changed path that belongs to it, so the caller can report \
             what triggered the scan"
        );
    }

    #[rstest]
    #[case::in_the_ignored_directory("ignored/repository")]
    #[case::is_the_ignored_directory("ignored")]
    fn test_find_repositories_to_scan_skips_a_repository_the_full_scan_skips(
        #[case] relative_repository_path: &str,
    ) {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let repository_path = temp_dir.join(relative_repository_path);
        let file_path = repository_path.join("file");

        crate::commands::tests::init_git_repository(&repository_path);
        std::fs::write(&file_path, "").unwrap();

        let mut config = crate::commands::tests::create_config(&temp_dir);
        let cache = Cache::open_in_memory().unwrap();

        config.ignored_directories.insert(temp_dir.join("ignored"));

        assert!(
            super::find_repositories_to_scan(&BTreeSet::from([file_path]), &config, &cache)
                .unwrap()
                .is_empty(),
            "the full scan does not look for repositories in the ignored directories, so the \
             monitor must not scan them either"
        );
    }

    #[test]
    fn test_find_repositories_to_scan_keeps_a_repository_below_an_ignored_search_directory_parent()
    {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let search_directory = temp_dir.join("search");
        let repository_path = search_directory.join("repository");
        let file_path = repository_path.join("file");

        crate::commands::tests::init_git_repository(&repository_path);
        std::fs::write(&file_path, "").unwrap();

        let mut config = crate::commands::tests::create_config(&search_directory);
        let cache = Cache::open_in_memory().unwrap();

        config
            .ignored_directories
            .insert(temp_dir.path().to_path_buf());

        assert_eq!(
            vec![repository_path],
            super::find_repositories_to_scan(&BTreeSet::from([file_path]), &config, &cache)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            "the full scan only skips the ignored directories it walks through, so it scans the \
             repositories of a search directory inside an ignored directory, and the monitor must \
             scan them too"
        );
    }

    #[rstest]
    #[case(Ok(true), true)]
    #[case(Ok(false), false)]
    #[case(Err(anyhow::anyhow!("can't determine")), false)]
    fn test_log_status(#[case] status: anyhow::Result<bool>, #[case] expected: bool) {
        assert_eq!(expected, super::log_status(status));
    }

    /// Test the behavior in case of a missing configuration file.
    /// It should not return an error, it should create the default configuration file.
    #[test]
    #[serial]
    fn test_config_file_does_not_exist() {
        let temp_dir = TempDirectoryBuilder::default().build().unwrap();
        let config_file_path = temp_dir.join("non_existent_file.config");
        let thread_handle = std::thread::spawn(move || {
            let mut cache = Cache::open_in_memory().unwrap();
            super::execute(&config_file_path, None, &mut cache, true, false).unwrap();
        });
        // Ensure the signals handlers are setup
        std::thread::sleep(Duration::from_secs(5));
        crate::commands::tests::send_sigint();
        thread_handle.join().unwrap();
    }

    #[test]
    #[serial]
    fn test_initial_scan() {
        let mut builder = TempDirectoryBuilder::default();
        let folder = builder.add_directory("folder");
        let repository = builder.in_directory(&folder, |builder| {
            let repository = builder.add_directory("repository");
            builder.in_directory(&repository, |builder| {
                builder.add_text_file(".gitignore", "a\nb\nc");
                builder.add_empty_file("a");
                builder.add_empty_file("b");
                builder.add_empty_file("c");
            });

            repository
        });
        let temp_dir = builder.build().unwrap();
        let folder_path = temp_dir.path_of(&folder);
        let repository_path = temp_dir.path_of(&repository);
        let config_file_path = folder_path.join("config.json");
        let config = crate::commands::tests::create_config(&folder_path);
        save_json_file(&config_file_path, &config).unwrap();
        crate::commands::tests::init_git_repository(&repository_path);
        let thread_handle = std::thread::spawn(move || {
            let mut cache = Cache::open_in_memory().unwrap();

            super::execute(&config_file_path, None, &mut cache, false, true).unwrap();

            cache
        });
        // Need to wait to ensure the internal Monitor is created by super::execute() to ensure
        // the signal will be handled.
        std::thread::sleep(Duration::from_secs(5));
        crate::commands::tests::send_sigint();
        let cache = thread_handle.join().unwrap();
        let paths = cache.paths().unwrap();
        assert_eq!(paths.len(), 3);
    }
}
