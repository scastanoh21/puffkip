//! Terminal dashboard for one pinned Puffkip host.
mod labels;
mod pages;
mod tabs;
use tabs::Tab;
pub(crate) mod theme;

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Terminal,
    backend::{CrosstermBackend, TestBackend},
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph, Wrap},
};

use crate::{
    mascot::{self, Mood},
    policy::{Decision, Outcome, Reason},
    protocol::{Job, Phase, Reply, Request, Response},
};
use theme::{SIGNATURE, TerminalGuard, Theme, is_action_key, terminal_attached};

/// Queue status, the selected ticket and animation refresh every second.
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// Daemon `Doctor` vitals refresh with every status tick. Only the full
/// client-side process scan for agent coverage and external builds is
/// throttled to this interval outside the agents and diagnostics panels, so
/// watching the queue does not keep scanning every process on the host.
const DOCTOR_INTERVAL: Duration = Duration::from_secs(10);
const MIB: u64 = 1024 * 1024;
const DETAIL_STEP: i32 = 3;
const HISTORY_LIMIT: usize = 32;

const SPARK_BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const GIB: u64 = 1024 * MIB;

const DEMO_HOST: &str = "a17c9e42d1b84f06a17c9e42d1b84f06";
const DEMO_INTEGRATIONS: &[&str] = &[
    "Shell adapters · installed (synthetic)",
    "MCP server · configured (synthetic)",
    "Agent skill · installed (synthetic)",
    "User service · not installed (synthetic)",
];
const DEMO_SCENES: usize = 6;
const DEMO_SNAPSHOT_SCENE: usize = 2;
const DEMO_BASE_SAMPLES: usize = 12;
const DEMO_SAMPLES: [(u64, bool); 17] = [
    (6840, true),
    (6612, true),
    (6730, true),
    (7020, true),
    (7480, false),
    (7880, false),
    (8110, false),
    (8240, false),
    (8300, false),
    (8342, false),
    (8370, false),
    (8394, false),
    (8260, true),
    (7980, true),
    (8394, false),
    (8500, false),
    (8620, false),
];
const DEMO_CPU_BP: [u64; 17] = [
    1842, 2210, 2650, 3120, 4580, 5210, 4890, 4320, 3780, 4100, 4720, 5340, 6120, 7480, 8210, 7640,
    6920,
];

/// Run the interactive dashboard against the caller's query function.
pub fn run(mut query: impl FnMut(Request) -> io::Result<Response>) -> io::Result<()> {
    run_with_scan(move |request, _fresh_scan| query(request))
}

/// Run the interactive dashboard where the query function also receives
/// whether `Doctor` should run a fresh client-side process scan. Daemon
/// `Doctor` vitals are refreshed on every tick regardless.
pub fn run_with_scan(
    mut query: impl FnMut(Request, bool) -> io::Result<Response>,
) -> io::Result<()> {
    if !terminal_attached(io::stdin().is_terminal(), io::stdout().is_terminal()) {
        return Err(io::Error::other(
            "dashboard requires an interactive terminal",
        ));
    }
    let mut app = App::new(Theme::from_env());
    let mut source = QuerySource { query: &mut query };
    interactive_loop(&mut app, &mut source)
}

/// Run an interactive demo driven by a deterministic synthetic sequence.
pub fn demo() -> io::Result<()> {
    if !terminal_attached(io::stdin().is_terminal(), io::stdout().is_terminal()) {
        return Err(io::Error::other(
            "dashboard requires an interactive terminal",
        ));
    }
    let mut app = App::new(Theme::from_env());
    app.demo = true;
    let mut source = DemoSource::new();
    interactive_loop(&mut app, &mut source)
}

/// Render the deterministic demo to plain text with an in-memory terminal.
pub fn snapshot(width: u16, height: u16) -> io::Result<String> {
    if width == 0 || height == 0 {
        return Ok(String::new());
    }
    let mut app = App::new(Theme::plain());
    app.demo = true;
    let mut source = DemoSource::new();
    source.load(DEMO_SNAPSHOT_SCENE, &mut app)?;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render(frame, &mut app))?;
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            line.push_str(buffer[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    Ok(out)
}

mod controls;
trait Source {
    fn settings(
        &mut self,
        _cmd: crate::settings::Command,
        _host: &str,
    ) -> io::Result<crate::settings::Snapshot> {
        Err(io::Error::other("Settings unavailable"))
    }
    fn refresh(&mut self, app: &mut App) -> io::Result<()>;
    fn refresh_why(&mut self, app: &mut App) -> io::Result<()>;
    fn interval(&self) -> Duration {
        REFRESH_INTERVAL
    }
}

struct QuerySource<'a, F> {
    query: &'a mut F,
}

impl<F: FnMut(Request, bool) -> io::Result<Response>> Source for QuerySource<'_, F> {
    fn settings(
        &mut self,
        cmd: crate::settings::Command,
        host: &str,
    ) -> io::Result<crate::settings::Snapshot> {
        crate::settings::Snapshot::decode((self.query)(Request::Settings(cmd), false)?, Some(host))
    }
    fn refresh(&mut self, app: &mut App) -> io::Result<()> {
        refresh_cycle(app, &mut *self.query, Instant::now())?;
        if let (Some(host), Some(status)) = (&app.pinned_host, &app.status) {
            app.labels.refresh(host, &status.jobs);
        }
        Ok(())
    }

    fn refresh_why(&mut self, app: &mut App) -> io::Result<()> {
        refresh_why(app, &mut |request| (self.query)(request, false))
    }
}

fn interactive_loop(app: &mut App, source: &mut impl Source) -> io::Result<()> {
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    let start = Instant::now();
    let mut next_refresh = start;
    loop {
        if Instant::now() >= next_refresh {
            source.refresh(app)?;
            next_refresh = Instant::now() + source.interval();
        }
        app.tick = (start.elapsed().as_millis() / 500) as u64;
        terminal.draw(|frame| render(frame, app))?;
        if app.quit {
            break;
        }
        let timeout = next_refresh.saturating_duration_since(Instant::now());
        if event::poll(timeout.min(Duration::from_millis(500)))?
            && let Event::Key(key) = event::read()?
            && is_action_key(&key)
        {
            // Groups and Settings take over the screen, so a held key must
            // not reopen them: they open on the initial press only.
            let repeat = key.kind == KeyEventKind::Repeat;
            match handle_key(app, key) {
                KeyOutcome::Quit => break,
                KeyOutcome::SelectionChanged => source.refresh_why(app)?,
                KeyOutcome::Refresh => next_refresh = Instant::now(),
                KeyOutcome::Unchanged => {}
                KeyOutcome::OpenGroups if !repeat => {
                    browse_groups(&mut terminal, app)?;
                    terminal.clear()?;
                    next_refresh = Instant::now();
                }
                KeyOutcome::OpenSettings if !repeat => {
                    controls::edit(&mut terminal, app, source)?;
                    terminal.clear()?;
                    next_refresh = Instant::now();
                }
                KeyOutcome::OpenGroups | KeyOutcome::OpenSettings => {}
            }
        }
    }
    Ok(())
}

fn browse_groups(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &App,
) -> io::Result<()> {
    let mut browser = crate::groups_ui::Browser::new(app.theme.color);
    let load = |by: &str| crate::views::interactive(app.pinned_host.as_deref(), by, app.demo);
    let mut view = load(&browser.group_by);
    let mut refresh = Instant::now() + Duration::from_secs(2);
    loop {
        terminal.draw(|f| browser.render(f, &view))?;
        let before = browser.group_by.clone();
        if event::poll(refresh.saturating_duration_since(Instant::now()))?
            && let Event::Key(k) = event::read()?
            && browser.key(k, &view)
        {
            return Ok(());
        }
        if Instant::now() >= refresh || before != browser.group_by {
            view = load(&browser.group_by);
            refresh = Instant::now() + Duration::from_secs(2);
        }
    }
}

#[derive(Clone, Debug)]
struct StatusView {
    draining: bool,
    total: usize,
    jobs: Vec<Job>,
}

#[derive(Clone, Debug)]
struct DoctorView {
    degraded: bool,
    diagnostics: Vec<String>,
    available: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ProcessScan {
    Complete,
    Partial,
    #[default]
    Unknown,
}

impl ProcessScan {
    fn parse(value: &str) -> Self {
        match value.trim() {
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            _ => Self::Unknown,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AgentInfo {
    orca: bool,
    name: String,
    path: String,
    herdr: String,
    /// Only a strict display token (`S-` plus 12 lowercase hex digits) may be
    /// retained from the additive field. Anything else stays hidden.
    session: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PathGapCounts {
    missing: usize,
    broken: usize,
}

fn parse_session_token(value: &str) -> Option<String> {
    let value = value.trim();
    let suffix = value.strip_prefix("S-")?;
    if suffix.len() == 12
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(value.to_owned())
    } else {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ExternalBuildInfo {
    name: String,
    rss_bytes: Option<u64>,
    agent: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct JobUsage {
    ticket: u64,
    cpu_bp: Option<u64>,
    rss_bytes: Option<u64>,
    root_cpu_bp: Option<u64>,
    root_rss_bytes: Option<u64>,
}

fn parse_usage_line(line: &str) -> Option<JobUsage> {
    let mut ticket = None;
    let mut cpu_bp = None;
    let mut rss_bytes = None;
    let mut root_cpu_bp = None;
    let mut root_rss_bytes = None;
    for token in line.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        match key {
            "usage_ticket" => ticket = parse_u64_unknown(value),
            "cpu_bp" => cpu_bp = parse_u64_unknown(value),
            "rss_bytes" => rss_bytes = parse_u64_unknown(value),
            "root_cpu_bp" => root_cpu_bp = parse_u64_unknown(value),
            "root_rss_bytes" => root_rss_bytes = parse_u64_unknown(value),
            _ => {}
        }
    }
    Some(JobUsage {
        ticket: ticket?,
        cpu_bp,
        rss_bytes,
        root_cpu_bp,
        root_rss_bytes,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DiagnosticView {
    daemon_version: Option<String>,
    swap_total_bytes: Option<u64>,
    swap_free_bytes: Option<u64>,
    swapout_bytes_per_sec: Option<u64>,
    external_builds: Option<u64>,
    process_scan: ProcessScan,
    agents: Vec<AgentInfo>,
    externals: Vec<ExternalBuildInfo>,
    usages: Vec<JobUsage>,
}

fn parse_u64_unknown(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || value == "unknown" {
        return None;
    }
    value.parse::<u64>().ok()
}

fn parse_agent_line(line: &str) -> Option<AgentInfo> {
    let mut name = None;
    let mut path = None;
    let mut herdr = None;
    let mut session = None;
    for token in line.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match key {
            "agent" => name = Some(value.to_owned()),
            "path" => path = Some(value.to_owned()),
            "herdr" => herdr = Some(value.to_owned()),
            "session" => session = parse_session_token(value),
            _ => {}
        }
    }
    let name = name?;
    Some(AgentInfo {
        orca: line.split_whitespace().any(|t| t == "orca=yes"),
        name,
        path: path.unwrap_or_else(|| "unknown".to_owned()),
        herdr: herdr.unwrap_or_else(|| "unknown".to_owned()),
        session,
    })
}

fn parse_external_line(line: &str) -> Option<ExternalBuildInfo> {
    let mut name = None;
    let mut rss_bytes = None;
    let mut agent = None;
    for token in line.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        match key {
            "external" if !value.is_empty() => name = Some(value.to_owned()),
            "rss_bytes" => rss_bytes = parse_u64_unknown(value),
            "agent" if !value.is_empty() => agent = Some(value.to_owned()),
            _ => {}
        }
    }
    let name = name?;
    Some(ExternalBuildInfo {
        name,
        rss_bytes,
        agent: agent.unwrap_or_else(|| "unknown".to_owned()),
    })
}

impl DiagnosticView {
    fn parse(diagnostics: &[String]) -> Self {
        let mut view = Self::default();
        for raw in diagnostics {
            let line = raw.trim();
            if let Some(value) = line.strip_prefix("daemon_version=") {
                let value = value.trim();
                if !value.is_empty() && value != "unknown" {
                    view.daemon_version = Some(value.to_owned());
                }
            } else if let Some(value) = line.strip_prefix("swap_total_bytes=") {
                view.swap_total_bytes = parse_u64_unknown(value);
            } else if let Some(value) = line.strip_prefix("swap_free_bytes=") {
                view.swap_free_bytes = parse_u64_unknown(value);
            } else if let Some(value) = line.strip_prefix("swapout_bytes_per_sec=") {
                view.swapout_bytes_per_sec = parse_u64_unknown(value);
            } else if let Some(value) = line.strip_prefix("external_builds=") {
                view.external_builds = parse_u64_unknown(value);
            } else if let Some(value) = line.strip_prefix("process_scan=") {
                view.process_scan = ProcessScan::parse(value);
            } else if line.starts_with("agent=")
                && let Some(agent) = parse_agent_line(line)
            {
                view.agents.push(agent);
            } else if line.starts_with("external=")
                && let Some(build) = parse_external_line(line)
            {
                view.externals.push(build);
            } else if line.starts_with("usage_ticket=")
                && let Some(usage) = parse_usage_line(line)
            {
                view.usages.push(usage);
            }
        }
        view
    }

    fn usage_for(&self, ticket: u64) -> Option<&JobUsage> {
        self.usages
            .iter()
            .rev()
            .find(|usage| usage.ticket == ticket)
    }

    fn path_gaps(&self) -> BTreeMap<&str, PathGapCounts> {
        let mut gaps: BTreeMap<&str, PathGapCounts> = BTreeMap::new();
        for agent in &self.agents {
            match agent.path.as_str() {
                "missing" => {
                    let counts = gaps.entry(agent.name.as_str()).or_default();
                    counts.missing = counts.missing.saturating_add(1);
                }
                "broken" => {
                    let counts = gaps.entry(agent.name.as_str()).or_default();
                    counts.broken = counts.broken.saturating_add(1);
                }
                _ => {}
            }
        }
        gaps
    }

    fn path_warning_text(&self) -> Option<String> {
        let gaps = self.path_gaps();
        if gaps.is_empty() {
            return None;
        }
        let parts = path_gap_details(&gaps);
        Some(format!(
            " ⚠ agent PATH {} · press e for details",
            parts.join(" · ")
        ))
    }

    fn daemon_version_label(&self) -> &str {
        self.daemon_version.as_deref().unwrap_or("unknown")
    }

    fn version_mismatch(&self) -> bool {
        self.daemon_version
            .as_deref()
            .is_some_and(|version| version != crate::brand::VERSION)
    }

    fn external_count_label(&self) -> String {
        match self.external_builds {
            Some(count) => count.to_string(),
            None => "unknown".to_owned(),
        }
    }

    fn has_external_builds(&self) -> bool {
        self.external_builds.is_some_and(|count| count > 0) || !self.externals.is_empty()
    }

    fn warning_external_count(&self) -> Option<u64> {
        let listed = self.externals.len() as u64;
        match self.external_builds {
            Some(count) if count > 0 => Some(count.max(listed)),
            Some(_) => (listed > 0).then_some(listed),
            None => (listed > 0).then_some(listed),
        }
    }
}

fn path_gap_details(gaps: &BTreeMap<&str, PathGapCounts>) -> Vec<String> {
    let mut missing = Vec::new();
    let mut broken = Vec::new();
    for (name, counts) in gaps {
        if counts.missing > 0 {
            missing.push(path_gap_agent(name, counts.missing));
        }
        if counts.broken > 0 {
            broken.push(path_gap_agent(name, counts.broken));
        }
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("missing: {}", missing.join(", ")));
    }
    if !broken.is_empty() {
        parts.push(format!("broken: {}", broken.join(", ")));
    }
    parts
}

fn path_gap_agent(name: &str, count: usize) -> String {
    if count > 1 {
        format!("{name} ×{count}")
    } else {
        name.to_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativePressureLevel {
    Normal,
    Warning,
    Critical,
    Unavailable,
    Unknown,
}

impl NativePressureLevel {
    fn parse(value: &str) -> Self {
        match value.trim() {
            "normal" => Self::Normal,
            "warning" => Self::Warning,
            "critical" => Self::Critical,
            "unavailable" => Self::Unavailable,
            _ => Self::Unknown,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Critical => "critical",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NativePressure {
    notification_level: Option<NativePressureLevel>,
    sysctl_level: Option<NativePressureLevel>,
}

impl NativePressure {
    fn notification_label(self) -> &'static str {
        self.notification_level
            .map_or("unknown", NativePressureLevel::label)
    }

    fn sysctl_label(self) -> &'static str {
        self.sysctl_level
            .map_or("unknown", NativePressureLevel::label)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Metrics {
    available: Option<u64>,
    total_bytes: Option<u64>,
    protected_mib: Option<u64>,
    pressure_closed: Option<bool>,
    sample_age: Option<u64>,
    head_memory_blocked: bool,
    cpu_bp: Option<u64>,
    load1: Option<u64>,
    load5: Option<u64>,
    load15: Option<u64>,
    psi_cpu_bp: Option<u64>,
    psi_memory_bp: Option<u64>,
    psi_io_bp: Option<u64>,
    native_pressure: Option<NativePressure>,
}

impl Metrics {
    fn from_diagnostics(available: Option<u64>, diagnostics: &[String]) -> Self {
        let mut metrics = Self {
            available,
            ..Self::default()
        };
        for diagnostic in diagnostics {
            if diagnostic == "head_memory_blocked=true" {
                metrics.head_memory_blocked = true;
            } else if let Some(value) = diagnostic
                .strip_prefix("total_bytes=")
                .and_then(|value| value.parse::<u64>().ok())
            {
                metrics.total_bytes = Some(value);
            } else if let Some(value) = diagnostic
                .strip_prefix("protected=")
                .and_then(|value| value.strip_suffix(" MiB"))
                .and_then(|value| value.trim().parse::<u64>().ok())
            {
                metrics.protected_mib = Some(value);
            } else if let Some(value) = diagnostic.strip_prefix("pressure=") {
                if value == "closed" {
                    metrics.pressure_closed = Some(true);
                } else if value == "open" {
                    metrics.pressure_closed = Some(false);
                }
            } else if let Some(value) = diagnostic
                .strip_prefix("sample_age=")
                .and_then(|value| value.strip_suffix(" ms"))
                .and_then(|value| value.parse::<u64>().ok())
            {
                metrics.sample_age = Some(value);
            } else if let Some(value) = diagnostic.strip_prefix("cpu_bp=") {
                metrics.cpu_bp = parse_u64_unknown(value);
            } else if let Some(value) = diagnostic.strip_prefix("load1=") {
                metrics.load1 = parse_u64_unknown(value);
            } else if let Some(value) = diagnostic.strip_prefix("load5=") {
                metrics.load5 = parse_u64_unknown(value);
            } else if let Some(value) = diagnostic.strip_prefix("load15=") {
                metrics.load15 = parse_u64_unknown(value);
            } else if let Some(value) = diagnostic.strip_prefix("notification_level=") {
                metrics
                    .native_pressure
                    .get_or_insert_default()
                    .notification_level = Some(NativePressureLevel::parse(value));
            } else if let Some(value) = diagnostic.strip_prefix("sysctl_pressure_level=") {
                metrics.native_pressure.get_or_insert_default().sysctl_level =
                    Some(NativePressureLevel::parse(value));
            } else if let Some(value) = diagnostic.strip_prefix("psi_cpu_bp=") {
                metrics.psi_cpu_bp = parse_u64_unknown(value);
            } else if let Some(value) = diagnostic.strip_prefix("psi_memory_bp=") {
                metrics.psi_memory_bp = parse_u64_unknown(value);
            } else if let Some(value) = diagnostic.strip_prefix("psi_io_bp=") {
                metrics.psi_io_bp = parse_u64_unknown(value);
            }
        }
        metrics
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SamplePoint {
    available: Option<u64>,
    pressure_closed: Option<bool>,
    cpu_bp: Option<u64>,
}

#[derive(Clone, Debug)]
struct WhyView {
    id: String,
    job: Job,
    decision: Option<Decision>,
}

/// The single panel drawn over the job view. Opening one closes any other, so
/// at most one overlay is ever active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Overlay {
    #[default]
    None,
    Help,
    Performance,
    Diagnostics,
    Integrations,
    Agents,
}

impl Overlay {
    /// Panels that show the client-side process scan (agent coverage and
    /// external builds) and therefore want a fresh scan every refresh.
    fn needs_live_scan(self) -> bool {
        matches!(self, Self::Diagnostics | Self::Agents)
    }
}

struct App {
    page: Tab,
    focused: bool,
    labels: labels::Labels,
    tick: u64,
    theme: Theme,
    demo: bool,
    pinned_host: Option<String>,
    status: Option<StatusView>,
    doctor: Option<DoctorView>,
    /// When the last fresh local process scan was applied. `None` forces a
    /// scan on the next refresh.
    scan_at: Option<Instant>,
    /// Client-side process-scan diagnostics captured by the last fresh scan,
    /// overlaid onto intermediate daemon `Doctor` refreshes.
    scan_lines: Vec<String>,
    agent_summary: Vec<String>,
    diagnostic_view: DiagnosticView,
    metrics: Metrics,
    history: VecDeque<SamplePoint>,
    selected: Option<usize>,
    why: Option<WhyView>,
    why_error: Option<String>,
    list_scroll: usize,
    active_scroll: usize,
    queue_scroll: usize,
    history_scroll: usize,
    detail_scroll: u16,
    detail_max_scroll: u16,
    overlay: Overlay,
    /// Report lines loaded when the performance panel opens.
    performance: Vec<String>,
    /// Help and performance share one scroll position.
    help_scroll: u16,
    help_max_scroll: u16,
    diagnostics_scroll: u16,
    diagnostics_max_scroll: u16,
    integrations_lines: Vec<String>,
    integrations_error: bool,
    integrations_scroll: u16,
    integrations_max_scroll: u16,
    agents_scroll: u16,
    agents_max_scroll: u16,
    quit: bool,
}

impl App {
    fn new(theme: Theme) -> Self {
        Self {
            page: Tab::Overview,
            focused: false,
            labels: labels::Labels::default(),
            theme,
            tick: 0,
            demo: false,
            pinned_host: None,
            status: None,
            doctor: None,
            scan_at: None,
            scan_lines: Vec::new(),
            agent_summary: Vec::new(),
            diagnostic_view: DiagnosticView::default(),
            metrics: Metrics::default(),
            history: VecDeque::new(),
            selected: None,
            why: None,
            why_error: None,
            list_scroll: 0,
            active_scroll: 0,
            queue_scroll: 0,
            history_scroll: 0,
            detail_scroll: 0,
            detail_max_scroll: 0,
            overlay: Overlay::None,
            performance: Vec::new(),
            help_scroll: 0,
            help_max_scroll: 0,
            diagnostics_scroll: 0,
            diagnostics_max_scroll: 0,
            integrations_lines: Vec::new(),
            integrations_error: false,
            integrations_scroll: 0,
            integrations_max_scroll: 0,
            agents_scroll: 0,
            agents_max_scroll: 0,
            quit: false,
        }
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new(Theme::default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOutcome {
    Unchanged,
    SelectionChanged,
    /// A panel that needs a fresh `Doctor` reading opened.
    Refresh,
    /// `g` opens Groups from the job view and from every overlay.
    OpenGroups,
    /// `s` opens Settings from the job view and from every overlay.
    OpenSettings,
    Quit,
}

fn handle_key(app: &mut App, key: KeyEvent) -> KeyOutcome {
    handle_key_with_coverage(app, key, crate::integrations::coverage)
}

/// Key map, identical in every overlay:
///
/// * `q`, `Ctrl-C` quit. `Esc` closes the open overlay, or quits from the job
///   view.
/// * `g` Groups, `s` Settings.
/// * `p` performance, `?`/`h` help, `d` diagnostics, `e` agents,
///   `i` integrations. Each toggles its own overlay and closes any other.
/// * `↑`/`↓` or `k`/`j` move, `Home`/`End` jump to the first or last job,
///   `PgUp`/`PgDn` scroll the visible panel.
fn handle_key_with_coverage(
    app: &mut App,
    key: KeyEvent,
    coverage: impl FnOnce() -> io::Result<Vec<String>>,
) -> KeyOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c') if ctrl => quit(app),
        _ if ctrl => KeyOutcome::Unchanged,
        KeyCode::Char('q') | KeyCode::Char('Q') => quit(app),
        KeyCode::Esc if app.overlay != Overlay::None => {
            app.overlay = Overlay::None;
            KeyOutcome::Unchanged
        }
        KeyCode::Tab | KeyCode::BackTab => {
            let reverse =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            pages::visit(app, pages::active(app).step(reverse))
        }
        KeyCode::Enter if app.overlay == Overlay::None => match app.page {
            Tab::Settings => KeyOutcome::OpenSettings,
            Tab::Overview => pages::visit(app, Tab::Jobs),
            Tab::Jobs => {
                app.focused = !app.focused;
                KeyOutcome::Unchanged
            }
            _ => KeyOutcome::Unchanged,
        },
        KeyCode::Esc if app.focused => {
            app.focused = false;
            KeyOutcome::Unchanged
        }
        KeyCode::Esc if app.page != Tab::Overview => pages::visit(app, Tab::Overview),
        KeyCode::Esc => quit(app),
        KeyCode::Char('g') => KeyOutcome::OpenGroups,
        KeyCode::Char('s') => KeyOutcome::OpenSettings,
        KeyCode::Char('p') => {
            if toggle_overlay(app, Overlay::Performance) {
                app.performance = performance_lines(app.demo);
            }
            KeyOutcome::Unchanged
        }
        KeyCode::Char('?') | KeyCode::Char('h') => {
            toggle_overlay(app, Overlay::Help);
            KeyOutcome::Unchanged
        }
        KeyCode::Char('d') | KeyCode::Char('D') => open_scan_overlay(app, Overlay::Diagnostics),
        KeyCode::Char('e') | KeyCode::Char('E') => open_scan_overlay(app, Overlay::Agents),
        KeyCode::Char('i') | KeyCode::Char('I') => {
            if toggle_overlay(app, Overlay::Integrations) {
                load_integrations(app, coverage);
            }
            KeyOutcome::Unchanged
        }
        KeyCode::Up | KeyCode::Char('k') => move_selection(app, -1),
        KeyCode::Down | KeyCode::Char('j') => move_selection(app, 1),
        KeyCode::Home => move_selection_to(app, 0),
        KeyCode::End => move_selection_to_last(app),
        KeyCode::PageUp => {
            scroll_details(app, -DETAIL_STEP);
            KeyOutcome::Unchanged
        }
        KeyCode::PageDown => {
            scroll_details(app, DETAIL_STEP);
            KeyOutcome::Unchanged
        }
        _ => KeyOutcome::Unchanged,
    }
}

fn quit(app: &mut App) -> KeyOutcome {
    app.quit = true;
    KeyOutcome::Quit
}

/// Close `target` when it is open, otherwise open it in place of any other
/// overlay with its scroll position reset. Returns whether it opened.
fn toggle_overlay(app: &mut App, target: Overlay) -> bool {
    if app.overlay == target {
        app.overlay = Overlay::None;
        return false;
    }
    app.overlay = target;
    match target {
        Overlay::None => {}
        Overlay::Help | Overlay::Performance => {
            app.help_scroll = 0;
            app.help_max_scroll = 0;
        }
        Overlay::Diagnostics => {
            app.diagnostics_scroll = 0;
            app.diagnostics_max_scroll = 0;
        }
        Overlay::Integrations => {
            app.integrations_scroll = 0;
            app.integrations_max_scroll = 0;
        }
        Overlay::Agents => {
            app.agents_scroll = 0;
            app.agents_max_scroll = 0;
        }
    }
    true
}

/// Toggle a panel that shows the process scan. Opening it asks for a fresh
/// local process scan immediately instead of waiting for the slow cadence.
fn open_scan_overlay(app: &mut App, target: Overlay) -> KeyOutcome {
    if toggle_overlay(app, target) && !app.demo {
        app.scan_at = None;
        return KeyOutcome::Refresh;
    }
    KeyOutcome::Unchanged
}

fn performance_lines(demo: bool) -> Vec<String> {
    if demo {
        return vec!["Demo · synthetic · peak 2 jobs · average 0.6".into()];
    }
    crate::performance::report(24)
        .map(|value| crate::performance::full_lines(&value))
        .unwrap_or_else(|_| {
            vec!["History unavailable · check the local daemon and database".into()]
        })
}

fn load_integrations(app: &mut App, coverage: impl FnOnce() -> io::Result<Vec<String>>) {
    app.integrations_error = false;
    if app.demo {
        app.integrations_lines = DEMO_INTEGRATIONS
            .iter()
            .map(|&line| line.to_owned())
            .collect();
        return;
    }
    match coverage() {
        Ok(lines) => app.integrations_lines = lines,
        Err(_) => {
            app.integrations_lines.clear();
            app.integrations_error = true;
        }
    }
}

fn move_selection(app: &mut App, delta: i32) -> KeyOutcome {
    let Some(count) = app.status.as_ref().map(|status| status.jobs.len()) else {
        return KeyOutcome::Unchanged;
    };
    if count == 0 {
        return KeyOutcome::Unchanged;
    }
    let current = app.selected.unwrap_or(0).min(count - 1) as i32;
    let next = (current + delta).clamp(0, count as i32 - 1) as usize;
    select_index(app, next)
}

fn move_selection_to(app: &mut App, index: usize) -> KeyOutcome {
    let Some(count) = app.status.as_ref().map(|status| status.jobs.len()) else {
        return KeyOutcome::Unchanged;
    };
    if count == 0 {
        return KeyOutcome::Unchanged;
    }
    select_index(app, index.min(count - 1))
}

fn move_selection_to_last(app: &mut App) -> KeyOutcome {
    let Some(count) = app.status.as_ref().map(|status| status.jobs.len()) else {
        return KeyOutcome::Unchanged;
    };
    if count == 0 {
        return KeyOutcome::Unchanged;
    }
    select_index(app, count - 1)
}

fn select_index(app: &mut App, next: usize) -> KeyOutcome {
    if app.selected == Some(next) {
        return KeyOutcome::Unchanged;
    }
    app.selected = Some(next);
    app.detail_scroll = 0;
    app.why = None;
    app.why_error = None;
    KeyOutcome::SelectionChanged
}

fn scroll_details(app: &mut App, delta: i32) {
    let (scroll, max) = match app.overlay {
        Overlay::Help | Overlay::Performance => (&mut app.help_scroll, app.help_max_scroll),
        Overlay::Diagnostics => (&mut app.diagnostics_scroll, app.diagnostics_max_scroll),
        Overlay::Integrations => (&mut app.integrations_scroll, app.integrations_max_scroll),
        Overlay::Agents => (&mut app.agents_scroll, app.agents_max_scroll),
        Overlay::None if matches!(app.page, Tab::Learning | Tab::Settings) => {
            (&mut app.help_scroll, app.help_max_scroll)
        }
        Overlay::None => (&mut app.detail_scroll, app.detail_max_scroll),
    };
    let requested = (i32::from(*scroll) + delta).max(0);
    *scroll = requested.min(i32::from(max)) as u16;
}

fn selected_job_id(app: &App) -> Option<String> {
    app.selected
        .and_then(|index| app.status.as_ref()?.jobs.get(index))
        .map(|job| job.id.clone())
}

/// Whether the next refresh should run a fresh local process scan: always
/// for the first reading and while a scan panel is open, otherwise every
/// `DOCTOR_INTERVAL`. Daemon `Doctor` vitals are refreshed on every tick.
fn scan_due(app: &App, now: Instant) -> bool {
    app.overlay.needs_live_scan()
        || app
            .scan_at
            .is_none_or(|at| now.saturating_duration_since(at) >= DOCTOR_INTERVAL)
}

/// Whether a diagnostic line belongs to the client-side process scan rather
/// than to the daemon's host vitals and queue diagnostics.
fn is_scan_line(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("process_scan=")
        || line.starts_with("external_builds=")
        || line.starts_with("uncertain_candidates=")
        || line.starts_with("external=")
        || line.starts_with("external_action=")
        || line.starts_with("agent=")
        || line.starts_with("agent_action=")
        || line.starts_with("warning=")
        || line.starts_with("coverage_")
}

fn split_scan_lines(diagnostics: &[String]) -> (Vec<String>, Vec<String>) {
    let mut daemon = Vec::new();
    let mut scan = Vec::new();
    for line in diagnostics {
        if is_scan_line(line) {
            scan.push(line.clone());
        } else {
            daemon.push(line.clone());
        }
    }
    (daemon, scan)
}

/// One live refresh: queue status, the selected ticket and daemon `Doctor`
/// vitals every time; the local process scan only when `scan_due`.
fn refresh_cycle(
    app: &mut App,
    query: &mut impl FnMut(Request, bool) -> io::Result<Response>,
    now: Instant,
) -> io::Result<()> {
    let fresh_scan = scan_due(app, now);
    refresh(app, query, fresh_scan)?;
    if fresh_scan {
        app.scan_at = Some(now);
    }
    Ok(())
}

fn refresh(
    app: &mut App,
    query: &mut impl FnMut(Request, bool) -> io::Result<Response>,
    fresh_scan: bool,
) -> io::Result<()> {
    let Response {
        host,
        result: status_result,
    } = query(Request::Status, false)?;
    if let Some(expected) = &app.pinned_host {
        check_same_host(expected, &host)?;
    }
    let expected_host = app.pinned_host.clone().unwrap_or_else(|| host.clone());
    let (draining, jobs, total) = match status_result {
        Reply::Status {
            draining,
            jobs,
            total,
        } => (draining, jobs, total),
        Reply::Error(message) => return Err(io::Error::other(format!("status: {message}"))),
        _ => return Err(invalid_reply("unexpected status reply")),
    };

    let Response {
        host: doctor_host,
        result: doctor_result,
    } = query(Request::Doctor, fresh_scan)?;
    check_same_host(&expected_host, &doctor_host)?;
    let doctor = match doctor_result {
        Reply::Doctor {
            degraded,
            diagnostics,
            available,
        } => DoctorView {
            degraded,
            diagnostics,
            available,
        },
        Reply::Error(message) => return Err(io::Error::other(format!("doctor: {message}"))),
        _ => return Err(invalid_reply("unexpected doctor reply")),
    };
    let (degraded, available) = (doctor.degraded, doctor.available);
    let (mut diagnostics, response_scan) = split_scan_lines(&doctor.diagnostics);

    let previous_id = selected_job_id(app);
    let selected = previous_id
        .and_then(|id| jobs.iter().position(|job| job.id == id))
        .or_else(|| (!jobs.is_empty()).then_some(0));
    let (why, why_error) = match selected.and_then(|index| jobs.get(index)) {
        Some(job) => fetch_why(&job.id, &expected_host, &mut |request| {
            query(request, false)
        })?,
        None => (None, None),
    };

    if fresh_scan {
        app.scan_lines = response_scan;
    }
    diagnostics.extend(app.scan_lines.iter().cloned());
    let doctor = DoctorView {
        degraded,
        diagnostics,
        available,
    };

    if app.pinned_host.is_none() {
        app.pinned_host = Some(expected_host);
    }
    if app.selected != selected {
        app.detail_scroll = 0;
    }
    app.status = Some(StatusView {
        draining,
        total,
        jobs,
    });
    let metrics = Metrics::from_diagnostics(doctor.available, &doctor.diagnostics);
    app.diagnostic_view = DiagnosticView::parse(&doctor.diagnostics);
    if app.overlay == Overlay::Agents && fresh_scan && !app.demo {
        app.agent_summary = crate::coverage::panel(&doctor.diagnostics);
    }
    app.doctor = Some(doctor);
    app.metrics = metrics;
    record_sample(app, metrics);
    app.selected = selected;
    app.why = why;
    app.why_error = why_error;
    Ok(())
}

fn record_sample(app: &mut App, metrics: Metrics) {
    if metrics.available.is_none() && metrics.pressure_closed.is_none() && metrics.cpu_bp.is_none()
    {
        return;
    }
    if app.history.len() >= HISTORY_LIMIT {
        app.history.pop_front();
    }
    app.history.push_back(SamplePoint {
        available: metrics.available,
        pressure_closed: metrics.pressure_closed,
        cpu_bp: metrics.cpu_bp,
    });
}

fn refresh_why(
    app: &mut App,
    query: &mut impl FnMut(Request) -> io::Result<Response>,
) -> io::Result<()> {
    let Some(expected_host) = app.pinned_host.clone() else {
        return Ok(());
    };
    let Some(id) = selected_job_id(app) else {
        app.why = None;
        app.why_error = None;
        return Ok(());
    };
    let (why, why_error) = fetch_why(&id, &expected_host, query)?;
    app.why = why;
    app.why_error = why_error;
    Ok(())
}

fn fetch_why(
    id: &str,
    expected_host: &str,
    query: &mut impl FnMut(Request) -> io::Result<Response>,
) -> io::Result<(Option<WhyView>, Option<String>)> {
    let response = query(Request::Why { id: id.to_owned() })?;
    check_same_host(expected_host, &response.host)?;
    match response.result {
        Reply::Job { job, decision } => {
            if job.id != id {
                return Err(invalid_reply("why reply did not match selected job"));
            }
            Ok((
                Some(WhyView {
                    id: id.to_owned(),
                    job,
                    decision,
                }),
                None,
            ))
        }
        Reply::Error(message) => Ok((None, Some(message))),
        _ => Err(invalid_reply("unexpected why reply")),
    }
}

fn check_same_host(expected: &str, observed: &str) -> io::Result<()> {
    if expected == observed {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("host mismatch: expected {expected}, received {observed}"),
    ))
}

fn invalid_reply(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn make_job(id: &str, ticket: u64, mib: u64, phase: Phase) -> Job {
    Job {
        duplicate_of: None,
        id: id.to_owned(),
        ticket,
        bytes: mib * MIB,
        phase,
    }
}

#[derive(Clone)]
struct DemoFrame {
    host: String,
    draining: bool,
    degraded: bool,
    available_bytes: u64,
    #[cfg(test)]
    pressure_closed: bool,
    jobs: Vec<Job>,
    total: usize,
    decisions: Vec<(String, Option<Decision>)>,
    prefer_id: &'static str,
    diagnostics: Vec<String>,
    history: Vec<SamplePoint>,
}

fn demo_frame(scene: usize) -> DemoFrame {
    let scene = scene % DEMO_SCENES;
    let prefix = (DEMO_BASE_SAMPLES + scene).min(DEMO_SAMPLES.len());
    let (available_mib, pressure_closed) = DEMO_SAMPLES[prefix - 1];
    let total_mib = 11671;
    let protected_mib = 2048;
    let sample_ms = 120 + scene as u64 * 20;
    let history = DEMO_SAMPLES[..prefix]
        .iter()
        .zip(DEMO_CPU_BP[..prefix].iter())
        .map(|(&(mib, closed), &cpu_bp)| SamplePoint {
            available: Some(mib * MIB),
            pressure_closed: Some(closed),
            cpu_bp: Some(cpu_bp),
        })
        .collect();
    let jobs = match scene {
        5 => vec![],
        4 => vec![make_job("typecheck", 2, 5120, Phase::Running)],
        0 | 1 => vec![
            make_job("build-web", 1, 6144, Phase::Running),
            make_job("typecheck", 2, 5120, Phase::Queued),
            make_job("vitest", 3, 768, Phase::Queued),
            make_job("package", 0, 256, Phase::Finished(0)),
        ],
        2 => vec![
            make_job("build-web", 1, 6144, Phase::Running),
            make_job("typecheck", 2, 5120, Phase::Queued),
            make_job("vitest", 3, 768, Phase::Queued),
            make_job("docker-compose", 4, 2048, Phase::Uncertain),
            make_job("package", 0, 256, Phase::Finished(0)),
        ],
        _ => vec![
            make_job("typecheck", 2, 5120, Phase::Running),
            make_job("vitest", 3, 768, Phase::Queued),
            make_job("docker-compose", 4, 2048, Phase::Queued),
            make_job("build-web", 1, 6144, Phase::Finished(0)),
            make_job("package", 0, 256, Phase::Finished(0)),
        ],
    };
    let decisions = match scene {
        4 | 5 => Vec::new(),
        0 | 1 => ["typecheck", "vitest"]
            .into_iter()
            .enumerate()
            .map(|(index, id)| {
                let mut reasons = Vec::new();
                if pressure_closed {
                    reasons.push(Reason::Pressure);
                }
                if index != 0 {
                    reasons.push(Reason::BehindHead);
                }
                reasons.push(Reason::AtCapacity);
                (
                    id.to_owned(),
                    Some(Decision {
                        evidence: None,
                        outcome: Outcome::Wait,
                        reasons,
                        pending_growth: 512 * MIB,
                        budget: (available_mib - protected_mib - 512) * MIB,
                    }),
                )
            })
            .collect(),
        2 => vec![
            (
                "typecheck".to_owned(),
                Some(Decision {
                    evidence: None,
                    outcome: Outcome::Wait,
                    reasons: vec![Reason::Pressure, Reason::InsufficientMemory],
                    pending_growth: 512 * MIB,
                    budget: 2048 * MIB,
                }),
            ),
            (
                "vitest".to_owned(),
                Some(Decision {
                    evidence: None,
                    outcome: Outcome::Wait,
                    reasons: vec![Reason::Pressure, Reason::BehindHead],
                    pending_growth: 0,
                    budget: 2048 * MIB,
                }),
            ),
        ],
        _ => vec![
            (
                "vitest".to_owned(),
                Some(Decision {
                    evidence: None,
                    outcome: Outcome::Wait,
                    reasons: vec![Reason::InsufficientMemory],
                    pending_growth: 512 * MIB,
                    budget: 512 * MIB,
                }),
            ),
            (
                "docker-compose".to_owned(),
                Some(Decision {
                    evidence: None,
                    outcome: Outcome::Wait,
                    reasons: vec![Reason::BehindHead, Reason::InsufficientMemory],
                    pending_growth: 512 * MIB,
                    budget: 512 * MIB,
                }),
            ),
        ],
    };
    let prefer_id = match scene {
        3 => "vitest",
        _ => "typecheck",
    };
    let mut diagnostics = Vec::new();
    if scene == 2 {
        diagnostics.push("sample_stale".to_owned());
    }
    diagnostics.push(format!("total_bytes={}", total_mib * MIB));
    diagnostics.push(format!("protected={protected_mib} MiB"));
    diagnostics.push(format!(
        "pressure={}",
        if pressure_closed { "closed" } else { "open" }
    ));
    diagnostics.push(format!("sample_ms={sample_ms}"));
    diagnostics.push("sample_age=12 ms".into());
    let external_count: u64 = match scene {
        2 => 2,
        0 | 1 | 3 => 1,
        _ => 0,
    };
    let swap_total = 4096 * MIB;
    let swap_free = 4096u64
        .saturating_sub(512 + scene as u64 * 64)
        .saturating_mul(MIB);
    let swap_rate = if pressure_closed {
        0
    } else {
        scene as u64 * 4096
    };
    diagnostics.push(format!("daemon_version={}", crate::brand::VERSION));
    diagnostics.push(format!("swap_total_bytes={swap_total}"));
    diagnostics.push(format!("swap_free_bytes={swap_free}"));
    diagnostics.push(format!("swapout_bytes_per_sec={swap_rate}"));
    diagnostics.push(format!("external_builds={external_count}"));
    diagnostics.push(format!(
        "process_scan={}",
        if scene == 2 { "partial" } else { "complete" }
    ));
    diagnostics.push(format!("cpu_bp={}", DEMO_CPU_BP[prefix - 1]));
    diagnostics.push(format!("load1={}", 96 + scene as u64 * 17));
    diagnostics.push(format!("load5={}", 84 + scene as u64 * 9));
    diagnostics.push(format!("load15={}", 72 + scene as u64 * 5));
    diagnostics.push(format!("psi_cpu_bp={}", 64 + scene as u64 * 21));
    diagnostics.push(format!(
        "psi_memory_bp={}",
        if pressure_closed {
            285
        } else {
            36 + scene as u64 * 4
        }
    ));
    diagnostics.push(format!("psi_io_bp={}", 42 + scene as u64 * 11));
    diagnostics.push("agent=claude path=covered herdr=yes session=S-0123456789ab".into());
    diagnostics.push("agent=codex path=partial herdr=unknown session=S-abcdef012345".into());
    diagnostics.push("agent=opencode path=unknown herdr=no orca=yes".into());
    if external_count >= 1 {
        diagnostics.push(format!("external=tsc rss_bytes={} agent=claude", 312 * MIB));
    }
    if external_count >= 2 {
        diagnostics.push(format!(
            "external=vitest rss_bytes={} agent=codex",
            256 * MIB
        ));
    }
    for job in &jobs {
        if !matches!(job.phase, Phase::Running | Phase::Uncertain) {
            continue;
        }
        let (cpu_bp, rss_bytes, root_cpu_bp, root_rss_bytes) = match job.id.as_str() {
            "build-web" => (11850, 420 * MIB, 8890, 210 * MIB),
            "docker-compose" => (1250, 96 * MIB, 980, 0),
            "typecheck" => (6420, 260 * MIB, 4890, 120 * MIB),
            _ => (2450, 128 * MIB, 1850, 64 * MIB),
        };
        let root_rss = if root_rss_bytes == 0 {
            "unknown".to_owned()
        } else {
            root_rss_bytes.to_string()
        };
        diagnostics.push(format!(
            "usage_ticket={} cpu_bp={cpu_bp} rss_bytes={rss_bytes} root_cpu_bp={root_cpu_bp} root_rss_bytes={root_rss}",
            job.ticket
        ));
    }
    DemoFrame {
        host: DEMO_HOST.to_owned(),
        draining: scene == 4,
        degraded: scene == 2,
        available_bytes: available_mib * MIB,
        #[cfg(test)]
        pressure_closed,
        total: jobs.len(),
        jobs,
        decisions,
        prefer_id,
        diagnostics,
        history,
    }
}

fn why_from_jobs(
    jobs: &[Job],
    decisions: &[(String, Option<Decision>)],
    selected: Option<usize>,
) -> (Option<WhyView>, Option<String>) {
    let Some(index) = selected else {
        return (None, None);
    };
    let Some(listed) = jobs.get(index) else {
        return (None, None);
    };
    let decision = decisions
        .iter()
        .find(|pair| pair.0 == listed.id)
        .and_then(|pair| pair.1.clone());
    (
        Some(WhyView {
            id: listed.id.clone(),
            job: listed.clone(),
            decision,
        }),
        None,
    )
}

struct DemoSource {
    current_scene: usize,
    next_scene: usize,
    frame: Option<DemoFrame>,
}

impl DemoSource {
    fn new() -> Self {
        Self {
            current_scene: 0,
            next_scene: 0,
            frame: None,
        }
    }

    fn load(&mut self, scene: usize, app: &mut App) -> io::Result<()> {
        let frame = demo_frame(scene);
        let previous_id = selected_job_id(app);
        let selected = previous_id
            .and_then(|id| frame.jobs.iter().position(|job| job.id == id))
            .or_else(|| frame.jobs.iter().position(|job| job.id == frame.prefer_id))
            .or_else(|| (!frame.jobs.is_empty()).then_some(0));
        let (why, why_error) = why_from_jobs(&frame.jobs, &frame.decisions, selected);
        if let Some(pinned) = app.pinned_host.as_deref() {
            check_same_host(pinned, &frame.host)?;
        } else {
            app.pinned_host = Some(frame.host.clone());
        }
        if app.selected != selected {
            app.detail_scroll = 0;
        }
        let mut metrics =
            Metrics::from_diagnostics(Some(frame.available_bytes), &frame.diagnostics);
        metrics.head_memory_blocked = matches!(scene, 2 | 3);
        app.status = Some(StatusView {
            draining: frame.draining,
            total: frame.total,
            jobs: frame.jobs.clone(),
        });
        app.doctor = Some(DoctorView {
            degraded: frame.degraded,
            diagnostics: frame.diagnostics.clone(),
            available: Some(frame.available_bytes),
        });
        app.diagnostic_view = DiagnosticView::parse(&frame.diagnostics);
        app.metrics = metrics;
        app.history.clear();
        for point in &frame.history {
            app.history.push_back(*point);
        }
        app.selected = selected;
        app.why = why;
        app.why_error = why_error;
        self.current_scene = scene % DEMO_SCENES;
        self.next_scene = (self.current_scene + 1) % DEMO_SCENES;
        self.frame = Some(frame);
        Ok(())
    }
}

impl Source for DemoSource {
    fn interval(&self) -> Duration {
        Duration::from_secs(3)
    }
    fn refresh(&mut self, app: &mut App) -> io::Result<()> {
        let scene = self.next_scene.min(DEMO_SCENES - 1);
        self.load(scene, app)
    }

    fn refresh_why(&mut self, app: &mut App) -> io::Result<()> {
        let Some(frame) = self.frame.as_ref() else {
            return Ok(());
        };
        let Some(id) = selected_job_id(app) else {
            app.why = None;
            app.why_error = None;
            return Ok(());
        };
        let Some(job) = frame.jobs.iter().find(|job| job.id == id).cloned() else {
            app.why = None;
            app.why_error = None;
            return Ok(());
        };
        let decision = frame
            .decisions
            .iter()
            .find(|pair| pair.0 == id)
            .and_then(|pair| pair.1.clone());
        app.why = Some(WhyView {
            id: job.id.clone(),
            job,
            decision,
        });
        app.why_error = None;
        Ok(())
    }
}

// This is an explanation of the last observed host state. Animation ticks
// neither poll the daemon nor advance the measurement history.
fn mood(app: &App) -> (Mood, &'static str) {
    let (draining, running, queued, uncertain, _) = summary(app);
    if draining {
        return (Mood::Drain, "Draining");
    }
    if uncertain > 0 {
        return (Mood::Alert, "Check jobs");
    }
    let pressure = app.metrics.pressure_closed;
    if pressure == Some(true) {
        return if queued > 0 && running == 0 {
            (Mood::Alert, "On hold")
        } else {
            (Mood::Puffy, "Pressure")
        };
    }
    if pressure.is_none() || app.metrics.available.is_none() {
        return (Mood::Alert, "No reading");
    }
    if app
        .history
        .iter()
        .rev()
        .nth(1)
        .is_some_and(|p| p.pressure_closed == Some(true))
    {
        return (Mood::Recovering, "Recovering");
    }
    if queued > 0 && (running == 0 || app.metrics.head_memory_blocked) {
        return (Mood::Alert, "Waiting");
    }
    if running > 0 {
        (Mood::Swimming, "Swimming")
    } else {
        (Mood::Idle, "Sleeping")
    }
}

fn render(frame: &mut ratatui::Frame<'_>, app: &mut App) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.width < 36 || area.height < 8 {
        render_tiny(frame, app, area);
        return;
    }
    let overview = app.page == Tab::Overview && app.overlay == Overlay::None;
    let fish = overview && area.width >= 80 && area.height >= 20;
    let panel_width = if fish { area.width - 18 } else { area.width };
    let mut header_content = header_lines(app, panel_width);
    header_content[0] = header_brand_line(app, area.width);
    if !overview {
        header_content.truncate(1);
    }
    header_content.insert(1, pages::active(app).line(app.theme, area.width));
    let footer_h = 1u16;
    let max_header = area.height.saturating_sub(footer_h + 2).max(1);
    let header_h = (header_content.len() as u16).min(max_header);
    let remaining_after_header = area.height.saturating_sub(header_h + footer_h);
    let show_vitals =
        overview && area.width >= 56 && area.height >= 18 && remaining_after_header >= 12;
    let vitals_h = if show_vitals {
        let inner_target = if area.height >= 28 { 5 } else { 4 };
        (inner_target + 2).min(remaining_after_header.saturating_sub(4))
    } else {
        0
    };
    let body_h = remaining_after_header.saturating_sub(vitals_h);
    let header_area = Rect::new(area.x, area.y, area.width, header_h);
    let vitals_area = Rect::new(area.x, area.y + header_h, panel_width, vitals_h);
    let body_area = Rect::new(area.x, area.y + header_h + vitals_h, area.width, body_h);
    let footer_area = Rect::new(
        area.x,
        area.y + header_h + vitals_h + body_h,
        area.width,
        footer_h,
    );
    if header_h > 0 {
        frame.render_widget(Paragraph::new(header_content), header_area);
    }
    if vitals_h > 0 {
        render_vitals(frame, app, vitals_area);
        if fish {
            let state = mood(app).0;
            let warning = state == Mood::Alert && app.metrics.pressure_closed == Some(true);
            let shape = if warning { Mood::Puffy } else { state };
            let sprite = mascot::sprite(shape, app.tick, app.theme.color);
            let fish_area = Rect::new(area.right() - 17, vitals_area.y - 1, 16, 6);
            frame.render_widget(Paragraph::new(sprite), fish_area);
            if warning {
                // Keep the pressure silhouette while signalling a blocked queue.
                let style = app.theme.fg(Color::Rgb(255, 129, 105));
                frame.render_widget(
                    Paragraph::new("█\n▀\n▀").style(style),
                    Rect::new(fish_area.right() - 1, fish_area.y, 1, 3),
                );
            }
        }
    }
    if body_h > 0 {
        render_body(frame, app, body_area);
    }
    let hint = match (app.overlay, app.page) {
        (Overlay::None, Tab::Jobs) if app.focused => {
            "Enter list · ↑↓ job · PgUp/PgDn scroll · q quit"
        }
        (Overlay::None, Tab::Jobs) => "Enter details · ↑↓ job · g groups · Esc overview · q quit",
        (Overlay::None, Tab::Settings) => "Enter editor · Esc overview · q quit",
        (Overlay::None, Tab::Learning) => "PgUp/PgDn scroll · Esc overview · q quit",
        _ => &footer_text(area.width, app.demo),
    };
    let footer = Paragraph::new(hint).style(app.theme.muted());
    frame.render_widget(footer, footer_area);
}

fn render_body(frame: &mut ratatui::Frame<'_>, app: &mut App, body_area: Rect) {
    match app.overlay {
        Overlay::Help | Overlay::Performance => return render_help(frame, app, body_area),
        Overlay::Diagnostics => return render_diagnostics(frame, app, body_area),
        Overlay::Integrations => return render_integrations(frame, app, body_area),
        Overlay::Agents => return render_agents(frame, app, body_area),
        Overlay::None => {}
    }
    match app.page {
        Tab::Learning | Tab::Settings => return render_help(frame, app, body_area),
        Tab::Jobs if app.focused => return render_details(frame, app, body_area),
        Tab::Jobs => return render_jobs_list(frame, app, body_area),
        _ => (),
    }
    if body_area.width >= 76 && body_area.height >= 8 {
        let fraction = if app.labels.visible() { 54 } else { 42 };
        let left_w = ((u32::from(body_area.width) * fraction) / 100) as u16;
        let left_w = left_w.clamp(40, body_area.width.saturating_sub(36));
        let gap = 1u16;
        let jobs_area = Rect::new(body_area.x, body_area.y, left_w, body_area.height);
        let details_area = Rect::new(
            body_area.x + left_w + gap,
            body_area.y,
            body_area.width.saturating_sub(left_w + gap),
            body_area.height,
        );
        render_job_cards(frame, app, jobs_area);
        if details_area.width > 0 {
            render_details(frame, app, details_area);
        }
    } else {
        let body_h = body_area.height;
        let jobs_h = if body_h >= 16 {
            ((u32::from(body_h) * 42) / 100) as u16
        } else if body_h >= 6 {
            ((body_h * 2) / 5).max(3)
        } else {
            body_h.div_ceil(2)
        };
        let jobs_h = if body_h <= 1 {
            body_h
        } else {
            jobs_h.clamp(1, body_h - 1)
        };
        let jobs_area = Rect::new(body_area.x, body_area.y, body_area.width, jobs_h);
        let details_area = Rect::new(
            body_area.x,
            body_area.y + jobs_h,
            body_area.width,
            body_h - jobs_h,
        );
        render_jobs_list(frame, app, jobs_area);
        if details_area.height > 0 {
            render_details(frame, app, details_area);
        }
    }
}

#[derive(Clone, Copy)]
enum RightKind {
    Full,
    Both,
    Minimal,
}

fn right_badges(theme: Theme, demo: bool, kind: RightKind) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    match kind {
        RightKind::Full => {
            spans.push(Span::styled(
                (if demo { "READ-ONLY" } else { "s Settings" }).to_owned(),
                theme.cyan_bold(),
            ));
            if demo {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    "DEMO · synthetic".to_owned(),
                    theme.amber_bold(),
                ));
            }
        }
        RightKind::Both => {
            spans.push(Span::styled(
                (if demo { "READ-ONLY" } else { "s Settings" }).to_owned(),
                theme.cyan_bold(),
            ));
            if demo {
                spans.push(Span::raw("  "));
                spans.push(Span::styled("DEMO".to_owned(), theme.amber_bold()));
            }
        }
        RightKind::Minimal => {
            if demo {
                spans.push(Span::styled("DEMO".to_owned(), theme.amber_bold()));
            } else {
                spans.push(Span::styled(
                    (if demo { "READ-ONLY" } else { "s Settings" }).to_owned(),
                    theme.cyan_bold(),
                ));
            }
        }
    }
    spans
}

fn daemon_version_text(app: &App) -> String {
    app.diagnostic_view.daemon_version_label().to_owned()
}

fn brand_spans(theme: Theme, tagline: bool, daemon: &str) -> (Vec<Span<'static>>, usize) {
    let mut spans = vec![Span::raw(" ")];
    for (index, symbol) in SIGNATURE.iter().enumerate() {
        let style = match index {
            0 | 2 => theme.mint_bold(),
            _ => theme.cyan_bold(),
        };
        let text = symbol.to_string();
        spans.push(Span::styled(text, style));
    }
    spans.push(Span::raw(" "));
    let name = crate::brand::NAME.to_owned();
    spans.push(Span::styled(name, theme.text_bold()));
    spans.push(Span::styled(
        format!(" {}", crate::brand::VERSION),
        theme.cyan_bold(),
    ));
    if tagline {
        spans.push(Span::styled(" · ".to_owned(), theme.slate()));
        let text = "control room".to_owned();
        spans.push(Span::styled(text, theme.muted()));
    }
    spans.push(Span::styled(" · daemon ".to_owned(), theme.slate()));
    let daemon_style = if daemon != "unknown" && daemon != crate::brand::VERSION {
        theme.amber_bold()
    } else {
        theme.text()
    };
    spans.push(Span::styled(daemon.to_owned(), daemon_style));
    let len = spans.iter().map(Span::width).sum();
    (spans, len)
}

fn try_brand_line(
    app: &App,
    width: usize,
    tagline: bool,
    kind: RightKind,
) -> Option<Line<'static>> {
    let theme = app.theme;
    let daemon = daemon_version_text(app);
    let (mut spans, left_len) = brand_spans(theme, tagline, &daemon);
    let badges = right_badges(theme, app.demo, kind);
    let right_len: usize = badges.iter().map(Span::width).sum();
    let separator = if right_len > 0 { 2 } else { 0 };
    if left_len + separator + right_len > width {
        return None;
    }
    if right_len > 0 {
        let pad = width.saturating_sub(left_len + right_len);
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        spans.extend(badges);
    }
    Some(Line::from(spans))
}

fn header_brand_line(app: &App, width: u16) -> Line<'static> {
    let width = usize::from(width);
    for kind in [RightKind::Full, RightKind::Both, RightKind::Minimal] {
        for tagline in [true, false] {
            if let Some(line) = try_brand_line(app, width, tagline, kind) {
                return line;
            }
        }
    }
    let daemon = daemon_version_text(app);
    let (spans, _) = brand_spans(app.theme, false, &daemon);
    Line::from(spans)
}

fn append_header_warnings(lines: &mut Vec<Line<'static>>, app: &App, width: usize) {
    let theme = app.theme;
    if let Some(count) = app.diagnostic_view.warning_external_count() {
        let plural = if count == 1 { "" } else { "s" };
        let text = format!(" ⚠ {count} external build{plural} detected · press e for details");
        lines.push(Line::from(Span::styled(
            fit_chars(&text, width),
            theme.amber_bold(),
        )));
    }
    if app.diagnostic_view.version_mismatch() {
        let text = format!(
            " ⚠ daemon version {} differs from CLI {}",
            app.diagnostic_view.daemon_version_label(),
            crate::brand::VERSION
        );
        lines.push(Line::from(Span::styled(
            fit_chars(&text, width),
            theme.amber_bold(),
        )));
    }
    if let Some(text) = app.diagnostic_view.path_warning_text() {
        lines.push(Line::from(Span::styled(
            fit_chars(&text, width),
            theme.amber_bold(),
        )));
    }
}

fn status_chip(
    theme: Theme,
    symbol: &'static str,
    style: Style,
    count: usize,
    word: &'static str,
) -> (Vec<Span<'static>>, usize) {
    let count_text = count.to_string();
    let width = 1 + 1 + count_text.chars().count() + 1 + word.chars().count();
    let spans = vec![
        Span::styled(format!("{symbol} "), style),
        Span::styled(count_text, theme.text_bold()),
        Span::raw(" "),
        Span::styled(word.to_owned(), theme.text()),
    ];
    (spans, width)
}

fn status_chips(
    theme: Theme,
    active: usize,
    queued: usize,
    uncertain: usize,
) -> Vec<(Vec<Span<'static>>, usize)> {
    vec![
        status_chip(theme, "●", theme.mint_bold(), active, "running"),
        status_chip(theme, "○", theme.cyan(), queued, "queued"),
        status_chip(theme, "◐", theme.amber_bold(), uncertain, "uncertain"),
    ]
}

fn host_mode_spans(theme: Theme, short: &str, draining: bool) -> (Vec<Span<'static>>, usize) {
    let (symbol, word, style) = if draining {
        ("▼", "draining", theme.amber_bold())
    } else {
        ("▲", "accepting", theme.mint_bold())
    };
    let spans = vec![
        Span::raw(" "),
        Span::styled("host ".to_owned(), theme.muted()),
        Span::styled(short.to_owned(), theme.mint_bold()),
        Span::raw("   "),
        Span::styled(format!("{symbol} {word}"), style),
    ];
    let len = 1 + 5 + short.chars().count() + 3 + 1 + 1 + word.chars().count();
    (spans, len)
}

fn header_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let theme = app.theme;
    let width_usize = usize::from(width);
    let mut lines = vec![header_brand_line(app, width)];
    let host = app.pinned_host.as_deref().unwrap_or("connecting");
    let short = short_host(host);
    let (draining, active, queued, uncertain, _total) = summary(app);
    if (62..76).contains(&width) {
        let mode = if draining {
            "▼ draining"
        } else {
            "▲ accepting"
        };
        let row = Line::from(vec![
            Span::styled(format!(" {short} "), theme.mint_bold()),
            Span::styled(
                mode,
                if draining {
                    theme.amber_bold()
                } else {
                    theme.mint()
                },
            ),
            Span::styled(format!("  ● {active} running"), theme.mint()),
            Span::styled(format!("  ○ {queued} queued"), theme.cyan()),
            Span::styled(format!("  ◐ {uncertain} uncertain"), theme.amber()),
        ]);
        if row.width() <= width_usize {
            lines.push(row);
            append_header_details(&mut lines, app, width_usize);
            return lines;
        }
    }
    let (host_spans, host_len) = host_mode_spans(theme, &short, draining);
    let chips = status_chips(theme, active, queued, uncertain);
    let chips_len: usize =
        chips.iter().map(|(_, len)| *len).sum::<usize>() + 3 * chips.len().saturating_sub(1);
    if host_len + 3 + chips_len <= width_usize {
        let mut spans = host_spans;
        spans.push(Span::raw("   "));
        for (index, (chip_spans, _)) in chips.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw("   "));
            }
            spans.extend(chip_spans);
        }
        lines.push(Line::from(spans));
        append_header_details(&mut lines, app, width_usize);
        return lines;
    }
    lines.push(Line::from(host_spans));
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_len = 0usize;
    let gap = "   ";
    for (chip_spans, chip_len) in chips {
        let needs_gap = usize::from(!current.is_empty()) * gap.chars().count();
        let leading = usize::from(current.is_empty());
        let needed = current_len + needs_gap + chip_len + leading;
        if !current.is_empty() && needed > width_usize {
            lines.push(Line::from(std::mem::take(&mut current)));
            current_len = 0;
        }
        if current.is_empty() {
            current.push(Span::raw(" "));
            current_len = 1;
        } else {
            current.push(Span::raw(gap));
            current_len += gap.chars().count();
        }
        current.extend(chip_spans);
        current_len += chip_len;
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    append_header_details(&mut lines, app, width_usize);
    lines
}

fn summary(app: &App) -> (bool, usize, usize, usize, usize) {
    match &app.status {
        Some(status) => {
            let active = status
                .jobs
                .iter()
                .filter(|job| matches!(job.phase, Phase::Running))
                .count();
            let queued = status
                .jobs
                .iter()
                .filter(|job| matches!(job.phase, Phase::Queued))
                .count();
            let uncertain = status
                .jobs
                .iter()
                .filter(|job| matches!(job.phase, Phase::Uncertain))
                .count();
            (status.draining, active, queued, uncertain, status.total)
        }
        None => (false, 0, 0, 0, 0),
    }
}

fn short_host(host: &str) -> String {
    const KEEP: usize = 8;
    if host.chars().count() > 12 {
        let mut short: String = host.chars().take(KEEP).collect();
        short.push('…');
        short
    } else {
        host.to_owned()
    }
}

fn format_gib(bytes: u64) -> String {
    let cents = (u128::from(bytes) * 100 + u128::from(GIB) / 2) / u128::from(GIB);
    let whole = cents / 100;
    let frac = cents % 100;
    format!("{whole}.{frac:02}")
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{} GiB", format_gib(bytes))
    } else if bytes >= MIB {
        format!("{} MiB", format_mib(bytes))
    } else if bytes >= 1024 {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

fn format_rate(bytes_per_sec: u64) -> String {
    format!("{}/s", format_bytes(bytes_per_sec))
}

fn format_optional_bytes(value: Option<u64>) -> String {
    value
        .map(format_bytes)
        .unwrap_or_else(|| "unknown".to_owned())
}

fn format_optional_rate(value: Option<u64>) -> String {
    value
        .map(format_rate)
        .unwrap_or_else(|| "unknown".to_owned())
}

fn format_bp_percent(value: u64) -> String {
    format!("{}.{:02}%", value / 100, value % 100)
}

fn format_optional_bp(value: Option<u64>) -> String {
    value
        .map(format_bp_percent)
        .unwrap_or_else(|| "unknown".to_owned())
}

fn format_centi(value: u64) -> String {
    format!("{}.{:02}", value / 100, value % 100)
}

fn format_optional_centi(value: Option<u64>) -> String {
    value
        .map(format_centi)
        .unwrap_or_else(|| "unknown".to_owned())
}

fn swap_summary(view: &DiagnosticView) -> String {
    format!(
        "total: {} · free: {} · swapout: {}",
        format_optional_bytes(view.swap_total_bytes),
        format_optional_bytes(view.swap_free_bytes),
        format_optional_rate(view.swapout_bytes_per_sec)
    )
}

fn append_header_details(lines: &mut Vec<Line<'static>>, app: &App, width: usize) {
    let text = format!(" Swap {}", swap_summary(&app.diagnostic_view));
    lines.push(Line::from(Span::styled(
        fit_chars(&text, width),
        app.theme.muted(),
    )));
    append_header_warnings(lines, app, width);
}

fn inset_h(rect: Rect, pad: u16) -> Rect {
    if rect.width > pad.saturating_mul(2) {
        Rect::new(
            rect.x + pad,
            rect.y,
            rect.width - pad.saturating_mul(2),
            rect.height,
        )
    } else {
        rect
    }
}

fn render_vitals(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let compact_title = area.width < 70;
    let mut title_spans = vec![Span::styled(" Vitals ".to_owned(), theme.cyan_bold())];
    if !compact_title {
        title_spans.push(Span::styled(
            if app.metrics.native_pressure.is_some() {
                "· memory, CPU, load & pressure  ".to_owned()
            } else {
                "· memory, CPU, load & PSI  ".to_owned()
            },
            theme.muted(),
        ));
    } else {
        title_spans.push(Span::raw(" "));
    }
    if let Some(doctor) = &app.doctor {
        if doctor.degraded {
            title_spans.push(Span::styled("Degraded ".to_owned(), theme.amber_bold()));
        } else {
            title_spans.push(Span::styled("Healthy ".to_owned(), theme.mint_bold()));
        }
    } else {
        title_spans.push(Span::styled("doctor connecting ".to_owned(), theme.muted()));
    }
    let (state, label) = mood(app);
    let accent = match state {
        Mood::Alert | Mood::Puffy | Mood::Drain => theme.amber_bold(),
        Mood::Idle | Mood::Recovering => theme.cyan_bold(),
        Mood::Swimming => theme.mint_bold(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border())
        .title(Line::from(title_spans))
        .title(Line::styled(format!(" {label} "), accent).right_aligned());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = inset_h(inner, 1);
    if content.width == 0 {
        return;
    }
    let width = usize::from(content.width);
    let memory_values: Vec<u64> = app
        .history
        .iter()
        .filter_map(|point| point.available)
        .collect();
    let pressure_values: Vec<bool> = app
        .history
        .iter()
        .filter_map(|point| point.pressure_closed)
        .collect();
    let cpu_values: Vec<u64> = app
        .history
        .iter()
        .filter_map(|point| point.cpu_bp)
        .collect();
    let mut lines = vec![memory_bar_line(theme, app.metrics, width)];
    if content.height >= 5 {
        lines.push(memory_history_line(theme, &memory_values, width));
    }
    if lines.len() < usize::from(content.height) {
        lines.push(pressure_history_line(
            theme,
            &pressure_values,
            app.metrics.sample_age,
            width,
        ));
    }
    if lines.len() < usize::from(content.height) {
        lines.push(cpu_load_line(theme, &cpu_values, app.metrics, width));
    }
    if lines.len() < usize::from(content.height) {
        if app.metrics.native_pressure.is_some() {
            lines.push(native_pressure_line(
                theme,
                app.metrics,
                &app.diagnostic_view,
                width,
            ));
        } else {
            lines.push(psi_line(theme, app.metrics, width));
        }
    }
    frame.render_widget(Paragraph::new(lines), content);
}

fn vital_label(theme: Theme, label: &str) -> Span<'static> {
    let padded = format!("{label:<9}");
    Span::styled(padded, theme.muted_bold())
}

fn memory_bar_fill(metrics: Metrics, bar_width: usize) -> usize {
    match (metrics.available, metrics.total_bytes) {
        (Some(available), Some(total)) if total > 0 => {
            ((u128::from(available) * bar_width as u128) / u128::from(total)) as usize
        }
        _ => 0,
    }
    .min(bar_width)
}

fn memory_bar_line(theme: Theme, metrics: Metrics, width: usize) -> Line<'static> {
    let bar_width = if width >= 96 {
        34
    } else if width >= 68 {
        22
    } else if width >= 62 {
        14
    } else {
        8
    };

    let text = match (metrics.available, metrics.total_bytes) {
        (Some(available), Some(total)) => {
            format!("{} / {} GiB", format_gib(available), format_gib(total))
        }
        (Some(available), None) => format!("{} GiB available", format_gib(available)),
        (None, Some(total)) => format!("unknown / {} GiB", format_gib(total)),
        (None, None) => "available unknown".to_owned(),
    };
    let margin = metrics
        .protected_mib
        .map(|mib| format!("  {} GiB margin", format_gib(mib.saturating_mul(MIB))))
        .unwrap_or_default();
    let bar_width = bar_width.min(width.saturating_sub(13 + text.len() + margin.len()));
    let filled = memory_bar_fill(metrics, bar_width);
    let mut spans = vec![vital_label(theme, "Memory"), Span::raw("  ")];
    if filled > 0 {
        spans.push(Span::styled("█".repeat(filled), theme.mint_bold()));
    }
    if bar_width > filled {
        spans.push(Span::styled(
            "░".repeat(bar_width - filled),
            theme.slate_dim(),
        ));
    }
    spans.push(Span::raw("  "));
    spans.push(Span::styled(text, theme.text_bold()));
    spans.push(Span::styled(margin, theme.muted()));
    Line::from(spans)
}

fn sample_count(count: usize) -> String {
    format!("{count} sample{}", if count == 1 { "" } else { "s" })
}

fn memory_history_line(theme: Theme, values: &[u64], width: usize) -> Line<'static> {
    let mut spans = vec![vital_label(theme, "History"), Span::raw("  ")];
    if values.is_empty() {
        spans.push(Span::styled("no samples yet".to_owned(), theme.muted()));
        return Line::from(spans);
    }
    let last = values[values.len() - 1];
    let min = values.iter().copied().min().unwrap_or(last);
    let max = values.iter().copied().max().unwrap_or(last);
    let full_summary = format!(
        "{}–{} GiB · {}",
        format_gib(min),
        format_gib(max),
        sample_count(values.len())
    );
    let compact_summary = format!("{} GiB · {}", format_gib(last), sample_count(values.len()));
    let label_with_gap = 9 + 2 + 2;
    let mut summary = full_summary;
    let mut capacity = width.saturating_sub(label_with_gap + summary.chars().count());
    if capacity < 4 {
        summary = compact_summary;
        capacity = width.saturating_sub(label_with_gap + summary.chars().count());
    }
    if capacity >= 4 {
        let shown = &values[values.len().saturating_sub(capacity)..];
        spans.push(Span::styled(sparkline_string(shown), theme.cyan_bold()));
        spans.push(Span::raw("  "));
        spans.push(Span::styled(summary, theme.text()));
    } else {
        spans.push(Span::styled(summary, theme.muted()));
    }
    Line::from(spans)
}

fn sparkline_string(values: &[u64]) -> String {
    let min = values.iter().copied().min().unwrap_or(0);
    let max = values.iter().copied().max().unwrap_or(0);
    let mut out = String::new();
    for &value in values {
        let level = if max == min {
            3
        } else {
            ((value.saturating_sub(min) as u128 * 7) / (max - min) as u128) as usize
        };
        out.push(SPARK_BLOCKS[level.min(SPARK_BLOCKS.len() - 1)]);
    }
    out
}

fn cpu_sparkline_string(values: &[u64]) -> String {
    let mut out = String::new();
    for &value in values {
        let capped = value.min(10_000);
        let level = ((u128::from(capped) * 7) / 10_000) as usize;
        out.push(SPARK_BLOCKS[level.min(SPARK_BLOCKS.len() - 1)]);
    }
    out
}

fn cpu_load_line(theme: Theme, values: &[u64], metrics: Metrics, width: usize) -> Line<'static> {
    let mut spans = vec![vital_label(theme, "CPU"), Span::raw("  ")];
    let prefix_len = 11;
    let load_summary = format!(
        "load 1/5/15 {} {} {}",
        format_optional_centi(metrics.load1),
        format_optional_centi(metrics.load5),
        format_optional_centi(metrics.load15)
    );
    let load_values = format!(
        "{} {} {}",
        format_optional_centi(metrics.load1),
        format_optional_centi(metrics.load5),
        format_optional_centi(metrics.load15)
    );
    let latest = metrics.cpu_bp;
    let mut summary = match latest {
        Some(bp) if width >= 76 => format!(
            "{} · {} · {load_summary}",
            format_bp_percent(bp),
            sample_count(values.len())
        ),
        Some(bp) => format!("{} · {load_summary}", format_bp_percent(bp)),
        None => format!("unknown · load {load_values}"),
    };
    let spark_capacity =
        |summary: &str| width.saturating_sub(prefix_len + 2 + summary.chars().count());
    if let Some(bp) = latest
        && spark_capacity(&summary) < 4
    {
        summary = format!("{} · load {load_values}", format_bp_percent(bp));
    }
    let capacity = spark_capacity(&summary);
    if latest.is_some() && capacity >= 4 {
        let shown = &values[values.len().saturating_sub(capacity)..];
        spans.push(Span::styled(cpu_sparkline_string(shown), theme.cyan_bold()));
        spans.push(Span::raw("  "));
        spans.push(Span::styled(summary, theme.text()));
    } else {
        summary = fit_chars(&summary, width.saturating_sub(prefix_len));
        spans.push(Span::styled(summary, theme.muted()));
    }
    Line::from(spans)
}

fn swap_pair_compact(view: &DiagnosticView) -> String {
    match (view.swap_free_bytes, view.swap_total_bytes) {
        (Some(free), Some(total)) => {
            let free_label = format_bytes(free);
            let total_label = format_bytes(total);
            if let (Some(free_number), Some(total_number)) = (
                free_label.strip_suffix(" GiB"),
                total_label.strip_suffix(" GiB"),
            ) {
                format!("{free_number}/{total_number} GiB")
            } else {
                format!("{free_label}/{total_label}")
            }
        }
        (Some(free), None) => format!("{}/unknown", format_bytes(free)),
        (None, Some(total)) => format!("unknown/{}", format_bytes(total)),
        (None, None) => "unknown".to_owned(),
    }
}

fn native_pressure_summary(
    pressure: NativePressure,
    view: &DiagnosticView,
    width: usize,
) -> String {
    let notify = pressure.notification_label();
    let sysctl = pressure.sysctl_label();
    let pair = swap_pair_compact(view);
    let rate = format_optional_rate(view.swapout_bytes_per_sec);
    let rate_known = view.swapout_bytes_per_sec.is_some();
    if matches!(notify, "unknown" | "unavailable") && !matches!(sysctl, "unknown" | "unavailable") {
        let short = format!("Pressure {sysctl} · swap free {pair}");
        let long = format!("{short} · out {rate}");
        let available = width.saturating_sub(11);
        return fit_chars(
            if rate_known && long.chars().count() <= available {
                &long
            } else {
                &short
            },
            available,
        );
    }
    let levels = format!("{notify}/{sysctl}");
    let mut candidates = vec![format!(
        "notify {notify} · sysctl {sysctl} · swap free {pair} · out {rate}"
    )];
    if rate_known {
        candidates.push(format!(
            "notify {notify} · sysctl {sysctl} · swap free {pair} · {rate}"
        ));
        candidates.push(format!(
            "notify {notify} · sysctl {sysctl} · swap {pair} · {rate}"
        ));
        candidates.push(format!("{levels} · swap free {pair} · {rate}"));
    }
    candidates.push(format!("{levels} · swap {pair} · out {rate}"));
    if rate_known {
        candidates.push(format!("{levels} · swap {pair} · {rate}"));
    }
    candidates.push(format!("{levels} · swap free {pair}"));
    candidates.push(format!("{levels} · swap {pair}"));
    candidates.push(format!("notify {notify} · sysctl {sysctl}"));
    let capacity = width.saturating_sub(11);
    if let Some(summary) = candidates
        .iter()
        .find(|candidate| candidate.chars().count() <= capacity)
    {
        return summary.clone();
    }
    let fallback = candidates.last().map_or("", String::as_str);
    fit_chars(fallback, capacity)
}

fn native_pressure_line(
    theme: Theme,
    metrics: Metrics,
    view: &DiagnosticView,
    width: usize,
) -> Line<'static> {
    let mut spans = vec![vital_label(theme, "macOS"), Span::raw("  ")];
    let summary = native_pressure_summary(metrics.native_pressure.unwrap_or_default(), view, width);
    spans.push(Span::styled(summary, theme.text()));
    Line::from(spans)
}

fn psi_line(theme: Theme, metrics: Metrics, width: usize) -> Line<'static> {
    let mut spans = vec![vital_label(theme, "PSI"), Span::raw("  ")];
    let full = format!(
        "cpu {} · mem {} · io {}",
        format_optional_bp(metrics.psi_cpu_bp),
        format_optional_bp(metrics.psi_memory_bp),
        format_optional_bp(metrics.psi_io_bp)
    );
    let compact = format!(
        "cpu {} mem {} io {}",
        format_optional_bp(metrics.psi_cpu_bp),
        format_optional_bp(metrics.psi_memory_bp),
        format_optional_bp(metrics.psi_io_bp)
    );
    let summary = if 11 + full.chars().count() <= width {
        full
    } else {
        compact
    };
    spans.push(Span::styled(
        fit_chars(&summary, width.saturating_sub(11)),
        theme.text(),
    ));
    Line::from(spans)
}

fn pressure_history_line(
    theme: Theme,
    values: &[bool],
    sample_age: Option<u64>,
    width: usize,
) -> Line<'static> {
    let mut spans = vec![vital_label(theme, "Pressure"), Span::raw("  ")];
    let closed_count = values.iter().filter(|&&closed| closed).count();
    let latest = values.last().copied();
    let base_summary = match latest {
        Some(closed) => format!(
            "{} · {closed_count} closed / {}",
            if closed { "closed" } else { "open" },
            sample_count(values.len())
        ),
        None => "no samples yet".to_owned(),
    };
    let base_summary = if width < 68 && latest.is_some() {
        format!(
            "{} · {closed_count}/{} held",
            if latest == Some(true) {
                "closed"
            } else {
                "open"
            },
            values.len()
        )
    } else {
        base_summary
    };
    let suffix = sample_age.map(|ms| format!(" · age {ms} ms"));
    let full_summary = match &suffix {
        Some(suffix) => format!("{base_summary}{suffix}"),
        None => base_summary.clone(),
    };
    let label_with_gap = 9 + 2 + 2;
    let full_capacity = width.saturating_sub(label_with_gap + full_summary.chars().count());
    let (summary, capacity) = if full_capacity >= 4 {
        (full_summary, full_capacity)
    } else {
        let compact = base_summary;
        let capacity = width.saturating_sub(label_with_gap + compact.chars().count());
        (compact, capacity)
    };
    if latest.is_some() && capacity >= 4 {
        let shown = &values[values.len().saturating_sub(capacity)..];
        for &closed in shown {
            if closed {
                spans.push(Span::styled("█".to_owned(), theme.amber_bold()));
            } else {
                spans.push(Span::styled("▂".to_owned(), theme.mint()));
            }
        }
        spans.push(Span::raw("  "));
        let style = if latest == Some(true) {
            theme.amber_bold()
        } else {
            theme.mint_bold()
        };
        spans.push(Span::styled(summary, style));
    } else {
        spans.push(Span::styled(summary, theme.muted()));
    }
    Line::from(spans)
}

fn footer_text(width: u16, demo: bool) -> String {
    let candidates: &[&str] = if demo {
        &[
            "DEMO · synthetic data · ↑↓ select · j/k move · PgUp/PgDn scroll · p Performance · g Groups · i integrations · e agents · d diagnostics · ? help · q quit · s Settings",
            "DEMO · synthetic · ↑↓/PgUp/PgDn · p Performance · g Groups · i integrations · e agents · d diagnostics · ? help · q quit · s Settings",
            "DEMO · p Performance · g Groups · i integrations · e agents · d diagnostics · ? help · q quit · s Settings",
            "DEMO g Groups s Settings e agents i integrations d diagnostics ? help q quit",
        ]
    } else {
        &[
            "↑↓ select · j/k move · PgUp/PgDn scroll · p Performance · g Groups · i integrations · e agents · d diagnostics · ? help · q quit · s Settings",
            "↑↓ select · PgUp/PgDn scroll · p Performance · g Groups · i integrations · e agents · d diagnostics · ? help · q quit · s Settings",
            "p Performance  g Groups  e agents  i integrations  d diagnostics  s Settings  ? help  q quit",
            "p Stats g Groups e agents i integrations d diagnostics s Settings ? help q quit",
            "s Settings  g Groups  i integrations  e agents  d diagnostics  ? help  q quit",
            "↑↓ · PgUp/PgDn · g Groups · i integrations · e agents · d diagnostics · ? help · s Settings",
            "e agents · d diagnostics · ? help · q quit",
        ]
    };
    let width = usize::from(width);
    candidates
        .iter()
        .find(|candidate| candidate.chars().count() < width)
        .map(|candidate| format!(" {candidate}"))
        .unwrap_or_else(|| " e agents · d diagnostics · ? help · q quit".to_owned())
}

fn render_help(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let theme = app.theme;
    let bordered = area.width >= 12 && area.height >= 3;
    let inner = if bordered {
        let daemon = daemon_version_text(app);
        let (mut title, _) = brand_spans(theme, false, &daemon);
        title.push(Span::styled(
            if app.overlay == Overlay::Performance {
                "  Performance · 24h ".to_owned()
            } else if app.overlay == Overlay::None {
                format!("  {:?} ", app.page)
            } else {
                "  help & shortcuts ".to_owned()
            },
            theme.cyan_bold(),
        ));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border())
            .title(Line::from(title));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = inset_h(inner, 1);
    let mut lines = Vec::new();
    if app.overlay == Overlay::None {
        lines = pages::summary(app);
    } else if app.overlay == Overlay::Performance {
        let report = &app.performance;
        lines.push(Line::from(Span::styled(
            "LOCAL SNAPSHOT    p return · PgUp/PgDn scroll",
            theme.mint_bold(),
        )));
        lines.push(Line::from(""));
        for line in report {
            let style = if line.starts_with("RESOURCE USE") || line.starts_with("Performance:") {
                theme.cyan_bold()
            } else if line.starts_with("Top ") || line.starts_with("Peak simultaneous") {
                theme.mint_bold()
            } else {
                theme.text()
            };
            lines.push(Line::from(Span::styled(line.clone(), style)));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Tab / Shift+Tab   Switch pages    Enter   Jobs, detail or editor",
            theme.mint_bold(),
        )));
        lines.push(Line::from(Span::styled(
            "p  Performance · last 24h snapshot · press again to return",
            theme.cyan_bold(),
        )));
        if app.demo {
            lines.push(Line::from(Span::styled(
                "DEMO · deterministic synthetic sequence — not live host data".to_owned(),
                theme.amber_bold(),
            )));
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            "NAVIGATION".to_owned(),
            theme.mint_bold(),
        )));
        lines.push(Line::from(Span::styled(
            "↑/↓ or j/k  select   Home/End  first/last job   PgUp/PgDn  scroll".to_owned(),
            theme.text(),
        )));
        lines.push(Line::from(vec![
            Span::styled("d".to_owned(), theme.cyan_bold()),
            Span::styled(
                "  diagnostics (full host, raw doctor, measurements)   ".to_owned(),
                theme.text(),
            ),
            Span::styled("?".to_owned(), theme.cyan_bold()),
            Span::styled(" or ".to_owned(), theme.text()),
            Span::styled("h".to_owned(), theme.cyan_bold()),
            Span::styled("  toggle help".to_owned(), theme.text()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Esc".to_owned(), theme.cyan_bold()),
            Span::styled("  close panel, then quit   ".to_owned(), theme.text()),
            Span::styled("q / Ctrl-C".to_owned(), theme.cyan_bold()),
            Span::styled("  quit from any view".to_owned(), theme.text()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("s".to_owned(), theme.cyan_bold()),
            Span::styled(
                "  Settings   S review   Enter confirm   Esc cancel".to_owned(),
                theme.text(),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("g".to_owned(), theme.cyan_bold()),
            Span::styled(
                "  Groups   ←/→ group by   Enter tickets   r reset   Esc back".to_owned(),
                theme.text(),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("i".to_owned(), theme.cyan_bold()),
            Span::styled(
                "  integrations overview (read-only; nothing is installed or changed)".to_owned(),
                theme.text(),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("e".to_owned(), theme.cyan_bold()),
            Span::styled(
                "  agents & external builds (PATH coverage, Herdr/Orca, session, RSS; read-only)"
                    .to_owned(),
                theme.text(),
            ),
        ]));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "STATUS LEGEND".to_owned(),
            theme.mint_bold(),
        )));
        lines.push(Line::from(vec![
            Span::styled("●".to_owned(), theme.mint_bold()),
            Span::styled(" running   ".to_owned(), theme.text()),
            Span::styled("○".to_owned(), theme.cyan()),
            Span::styled(" queued   ".to_owned(), theme.text()),
            Span::styled("◐".to_owned(), theme.amber_bold()),
            Span::styled(" uncertain   ".to_owned(), theme.text()),
            Span::styled("✓".to_owned(), theme.muted_bold()),
            Span::styled(" done   ".to_owned(), theme.text()),
            Span::styled("×".to_owned(), theme.muted()),
            Span::styled(" cancelled   ".to_owned(), theme.text()),
            Span::styled("!".to_owned(), theme.amber()),
            Span::styled(" rejected".to_owned(), theme.text()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("▲".to_owned(), theme.mint_bold()),
            Span::styled(" accepting   ".to_owned(), theme.text()),
            Span::styled("▼".to_owned(), theme.amber_bold()),
            Span::styled(" draining".to_owned(), theme.text()),
        ]));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "READING THE BOARD".to_owned(),
            theme.mint_bold(),
        )));
        lines.push(Line::from(
        "Puffkip sleeps at idle, swims during work, inflates under pressure and alerts on holds. Recovery follows a closed reading. Drain takes precedence.",
    ));
        lines.push(Line::from(
        "Active = running and uncertain jobs. Queue = FIFO waiting jobs; the head is never behind itself.",
    ));
        lines.push(Line::from(
        "Memory bar is available / total GiB. Sparklines record real observed samples; missing values are not invented.",
    ));
        lines.push(Line::from(
        "Host CPU sparkline, load 1/5/15 and Linux PSI CPU/memory/IO come from doctor diagnostics; scaled values are divided by 100 and unknown stays unknown. macOS shows notification/sysctl pressure levels and swap usage instead.",
    ));
        lines.push(Line::from(
        "Selected job usage comes from active usage_ticket readings: tree then root CPU and RSS; CPU may exceed 100% and RSS utilization divides live tree RSS by the reservation, or reads unknown when it cannot be computed.",
    ));
        lines.push(Line::from(
        "Blockers explain admission waits in plain language; the host margin is never overridden.",
    ));
        lines.push(Line::from(
        "CLI and daemon versions are shown in the brand line and diagnostics; a missing daemon_version reads unknown.",
    ));
        lines.push(Line::from(
        "Swap total, free and swap-out rate come from doctor diagnostics, and unknown values stay unknown.",
    ));
        lines.push(Line::from(
        "An amber warning appears on the main view when external builds are detected or an agent PATH is missing/broken, grouped by agent with repeat counts; press e for agent PATH coverage, Herdr/Orca, session tokens, launcher remedies and per-build RSS.",
    ));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "READ-ONLY & PRIVACY".to_owned(),
            theme.mint_bold(),
        )));
        lines.push(Line::from(
        "Main view keeps the host short and hides full host, raw bytes and doctor diagnostics; press d for them.",
    ));
        lines.push(Line::from(
        "Monitoring is read-only. Settings pins the host and requires confirmation for changes.",
    ));
        lines.push(Line::from(
            "Host vitals refresh every second; the local process scan every 10 s; opening e or d scans at once and keeps it live while open.",
        ));
        lines.push(Line::from(
        "The integrations overview reads local coverage only when i is pressed; the demo uses synthetic status.",
    ));
        lines.push(Line::from(
        "NO_COLOR disables color accents. No argv, environment, credentials or output are displayed.",
    ));
    }
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_rows = u16::try_from(paragraph.line_count(content.width)).unwrap_or(u16::MAX);
    let visible = content.height.max(1);
    let max_scroll = total_rows.saturating_sub(visible);
    app.help_max_scroll = max_scroll;
    if app.help_scroll > max_scroll {
        app.help_scroll = max_scroll;
    }
    let scroll = app.help_scroll;
    let paragraph = paragraph.scroll((scroll, 0));
    frame.render_widget(paragraph, content);
}

#[derive(Clone, Copy)]
enum CardAccent {
    Active,
    Queue,
    Recent,
}

impl CardAccent {
    fn style(self, theme: Theme) -> Style {
        match self {
            CardAccent::Active => theme.mint_bold(),
            CardAccent::Queue => theme.cyan_bold(),
            CardAccent::Recent => theme.muted_bold(),
        }
    }
}

struct JobCardSpec<'a> {
    labels: &'a labels::Labels,
    title: &'static str,
    accent: CardAccent,
    indices: &'a [usize],
    selected: Option<usize>,
    loaded: bool,
    contains_selected: bool,
    empty: &'static str,
}

fn render_job_cards(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let loaded = app.status.is_some();
    let jobs = app
        .status
        .as_ref()
        .map(|status| status.jobs.clone())
        .unwrap_or_default();
    let selected = app.selected;
    let active_indices: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| matches!(job.phase, Phase::Running | Phase::Uncertain))
        .map(|(index, _)| index)
        .collect();
    let queued_indices: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| matches!(job.phase, Phase::Queued))
        .map(|(index, _)| index)
        .collect();
    let recent_indices: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| !matches!(job.phase, Phase::Running | Phase::Uncertain | Phase::Queued))
        .map(|(index, _)| index)
        .collect();
    let mut cards: Vec<(CardAccent, &'static str, Vec<usize>, &'static str)> = vec![
        (
            CardAccent::Active,
            "Active",
            active_indices,
            "No active jobs — host is clear.",
        ),
        (
            CardAccent::Queue,
            "Queue",
            queued_indices,
            "Queue is empty — nothing waiting.",
        ),
    ];
    if !recent_indices.is_empty() {
        cards.push((
            CardAccent::Recent,
            "Recent",
            recent_indices,
            "No recent jobs.",
        ));
    }
    if area.height < (cards.len() as u16) * 3 && cards.len() > 2 {
        cards.pop();
    }
    let desired: Vec<u16> = cards
        .iter()
        .map(|(_, _, indices, _)| {
            if indices.is_empty() {
                3
            } else {
                (indices.len() as u16).saturating_add(3)
            }
        })
        .collect();
    let gap = card_gap(area.height, cards.len());
    let count = cards.len() as u16;
    let available = area.height.saturating_sub(gap * count.saturating_sub(1));
    let heights = allocate_heights(&desired, available);
    let mut y = area.y;
    for (index, (accent, title, indices, empty)) in cards.into_iter().enumerate() {
        let height = heights.get(index).copied().unwrap_or(0);
        if height == 0 {
            continue;
        }
        let rect = Rect::new(area.x, y, area.width, height);
        let contains_selected = selected.is_some_and(|sel| indices.contains(&sel));
        let scroll = match accent {
            CardAccent::Active => &mut app.active_scroll,
            CardAccent::Queue => &mut app.queue_scroll,
            CardAccent::Recent => &mut app.history_scroll,
        };
        let spec = JobCardSpec {
            labels: &app.labels,
            title,
            accent,
            indices: &indices,
            selected,
            loaded,
            contains_selected,
            empty,
        };
        render_job_card(frame, theme, rect, &jobs, &spec, scroll);
        y = y.saturating_add(height).saturating_add(gap);
    }
}

fn card_gap(height: u16, count: usize) -> u16 {
    if height >= 20 && count > 1 { 1 } else { 0 }
}

fn allocate_heights(desired: &[u16], available: u16) -> Vec<u16> {
    let count = desired.len();
    if count == 0 {
        return Vec::new();
    }
    let count_u16 = count as u16;
    let min_per = if available >= 3 * count_u16 {
        3
    } else {
        (available / count_u16).max(1)
    };
    let mut heights = vec![min_per; count];
    let mut remaining = available.saturating_sub(min_per * count_u16);
    while remaining > 0 {
        let mut best: Option<usize> = None;
        for (index, &target) in desired.iter().enumerate() {
            if heights[index] < target
                && best.is_none_or(|current| {
                    target.saturating_sub(heights[index])
                        > desired[current].saturating_sub(heights[current])
                })
            {
                best = Some(index);
            }
        }
        if let Some(index) = best {
            heights[index] += 1;
            remaining -= 1;
        } else {
            for height in &mut heights {
                if remaining == 0 {
                    break;
                }
                *height += 1;
                remaining -= 1;
            }
        }
    }
    heights
}

fn render_job_card(
    frame: &mut ratatui::Frame<'_>,
    theme: Theme,
    area: Rect,
    jobs: &[Job],
    spec: &JobCardSpec<'_>,
    scroll: &mut usize,
) {
    if area.width < 8 || area.height < 2 {
        return;
    }
    let border_style = if spec.contains_selected {
        theme.cyan()
    } else {
        theme.border()
    };
    let title_line = Line::from(vec![
        Span::styled(format!(" {} ", spec.title), spec.accent.style(theme)),
        Span::styled(format!("· {} ", spec.indices.len()), theme.muted()),
    ]);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(title_line);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 2 || inner.height == 0 {
        return;
    }
    if spec.indices.is_empty() {
        let message = if spec.loaded {
            spec.empty
        } else {
            "Waiting for status..."
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {message}"),
                theme.muted(),
            ))),
            inner,
        );
        return;
    }
    let show_header = inner.height >= 2 && (inner.height > 2 || spec.indices.len() < 2);
    let rows_capacity = if show_header {
        usize::from(inner.height - 1)
    } else {
        usize::from(inner.height)
    };
    let selected_position = spec
        .selected
        .and_then(|selected| spec.indices.iter().position(|&index| index == selected));
    adjust_window(scroll, selected_position, spec.indices.len(), rows_capacity);
    let start = (*scroll).min(spec.indices.len());
    let end = (start + rows_capacity).min(spec.indices.len());
    let name_width = job_name_width(inner.width);
    let mut lines = Vec::new();
    if show_header {
        lines.push(job_header_line(theme, name_width, spec.labels.visible()));
    }
    if start < end {
        for &job_index in &spec.indices[start..end] {
            let Some(job) = jobs.get(job_index) else {
                continue;
            };
            let selected = spec.selected == Some(job_index);
            lines.push(job_row_line(
                theme,
                job,
                selected,
                name_width,
                inner.width,
                spec.labels,
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn adjust_window(scroll: &mut usize, selected_row: Option<usize>, count: usize, capacity: usize) {
    if count == 0 {
        *scroll = 0;
        return;
    }
    if capacity == 0 {
        *scroll = (*scroll).min(count - 1);
        return;
    }
    let max_scroll = count.saturating_sub(capacity);
    if let Some(row) = selected_row {
        if row < *scroll {
            *scroll = row;
        } else if row >= *scroll + capacity {
            *scroll = row + 1 - capacity;
        }
    }
    *scroll = (*scroll).min(max_scroll);
}

fn adjust_list_window(
    scroll: &mut usize,
    selected_row: Option<usize>,
    anchor: Option<usize>,
    count: usize,
    capacity: usize,
) {
    if count == 0 {
        *scroll = 0;
        return;
    }
    if capacity == 0 {
        *scroll = (*scroll).min(count - 1);
        return;
    }
    let max_scroll = count.saturating_sub(capacity);
    if let (Some(row), Some(anchor)) = (selected_row, anchor) {
        if row < *scroll {
            *scroll = anchor;
        } else if row >= *scroll + capacity {
            let mut target = row + 1 - capacity;
            if capacity >= 2 && anchor > target {
                target = anchor;
            }
            *scroll = target;
        }
    }
    *scroll = (*scroll).min(max_scroll);
}

const STATUS_WIDTH: usize = 11;
const MEMORY_WIDTH: usize = 5;
const TICKET_WIDTH: usize = 3;
const JOB_FIXED_WIDTH: usize = TICKET_WIDTH + MEMORY_WIDTH + STATUS_WIDTH + 3;

fn job_name_width(inner_width: u16) -> usize {
    usize::from(inner_width)
        .saturating_sub(2)
        .saturating_sub(JOB_FIXED_WIDTH)
        .max(1)
}

fn fit_chars(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_owned();
    }
    if width <= 1 {
        return text.chars().take(width).collect();
    }
    let mut out: String = text.chars().take(width - 1).collect();
    out.push('…');
    out
}

fn job_header_line(theme: Theme, name_width: usize, labeled: bool) -> Line<'static> {
    let text = format!(
        " {:<ticket$} {:<name$} {:>memory$} {:<status$}",
        "#",
        if labeled && name_width >= 27 {
            "Agent → Launcher · Worktree"
        } else if labeled && name_width >= 10 {
            "Origin/Job"
        } else {
            "Job"
        },
        "MiB",
        "Status/Time",
        ticket = TICKET_WIDTH,
        name = name_width,
        memory = MEMORY_WIDTH,
        status = STATUS_WIDTH
    );
    Line::from(Span::styled(text, theme.muted_bold()))
}

fn job_row_line(
    theme: Theme,
    job: &Job,
    selected: bool,
    name_width: usize,
    inner_width: u16,
    labels: &labels::Labels,
) -> Line<'static> {
    let ticket = format!("#{:<width$}", job.ticket, width = TICKET_WIDTH - 1);
    let mib = format!("{:>width$}", format_mib(job.bytes), width = MEMORY_WIDTH);
    let name_width =
        name_width.saturating_sub(ticket.len() - TICKET_WIDTH + mib.len() - MEMORY_WIDTH);
    let row = labels.get(job.ticket);
    let text = row.map(|r| r.summary(name_width, &job.id));
    let id = labels::column(text.as_deref().unwrap_or(&job.id), name_width);
    let display = match labels.elapsed(job) {
        Some(clock) if clock.len() <= 5 => format!(
            "{} {clock}",
            if job.phase == Phase::Queued {
                "Wait"
            } else {
                "Run"
            }
        ),
        Some(clock) => format!("{} {clock}", phase_symbol(&job.phase)),
        None => phase_display(&job.phase),
    };
    let status = format!(
        "{:<width$}",
        fit_chars(&display, STATUS_WIDTH),
        width = STATUS_WIDTH
    );
    let text = format!(" {ticket} {id} {mib} {status}");
    if selected {
        let padded = if text.chars().count() < usize::from(inner_width) {
            format!("{text} ")
        } else {
            text
        };
        return Line::from(Span::styled(padded, theme.selected()));
    }
    Line::from(vec![
        Span::styled(format!(" {ticket} "), theme.muted()),
        Span::styled(
            id,
            if row.is_some() {
                theme.cyan()
            } else {
                theme.text()
            },
        ),
        Span::raw(" "),
        Span::styled(mib, theme.text()),
        Span::raw(" "),
        Span::styled(status, phase_style(theme, &job.phase)),
    ])
}

fn phase_symbol(phase: &Phase) -> &'static str {
    match phase {
        Phase::Running => "●",
        Phase::Queued => "○",
        Phase::Uncertain => "◐",
        Phase::Finished(_) => "✓",
        Phase::Cancelled => "×",
        Phase::Rejected => "!",
    }
}

fn phase_word(phase: &Phase) -> String {
    match phase {
        Phase::Running => "running".to_owned(),
        Phase::Queued => "queued".to_owned(),
        Phase::Uncertain => "uncertain".to_owned(),
        Phase::Cancelled => "cancelled".to_owned(),
        Phase::Rejected => "rejected".to_owned(),
        Phase::Finished(code) => format!("done {code}"),
    }
}

fn phase_display(phase: &Phase) -> String {
    format!("{} {}", phase_symbol(phase), phase_word(phase))
}

fn phase_style(theme: Theme, phase: &Phase) -> Style {
    match phase {
        Phase::Running => theme.mint_bold(),
        Phase::Uncertain => theme.amber_bold(),
        Phase::Queued => theme.cyan(),
        Phase::Finished(_) => theme.muted_bold(),
        Phase::Cancelled => theme.muted(),
        Phase::Rejected => theme.amber(),
    }
}

enum RowItem {
    Section(&'static str, usize, CardAccent),
    Job(usize),
}

fn render_jobs_list(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let loaded = app.status.is_some();
    let total = app.status.as_ref().map_or(0, |status| status.total);
    let jobs = app
        .status
        .as_ref()
        .map(|status| status.jobs.clone())
        .unwrap_or_default();
    let title = if loaded {
        format!(" Jobs ({}/{}) ", jobs.len(), total)
    } else {
        " Jobs ".to_owned()
    };
    let bordered = area.width >= 12 && area.height >= 3;
    let inner = if bordered {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border())
            .title(Line::from(Span::styled(title, theme.cyan_bold())));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if !loaded {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Waiting for status...".to_owned(),
                theme.muted(),
            ))),
            inner,
        );
        return;
    }
    if jobs.is_empty() {
        let mut lines = vec![Line::from(Span::styled(
            " ✓ Queue is clear.".to_owned(),
            theme.mint_bold(),
        ))];
        if inner.height >= 2 {
            lines.push(Line::from(Span::styled(
                "   Nothing is running or waiting. Press ? for help.".to_owned(),
                theme.muted(),
            )));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        return;
    }
    if inner.height <= 1 {
        let selected = app.selected.unwrap_or(0).min(jobs.len() - 1);
        app.list_scroll = selected;
        let name_width = job_name_width(inner.width);
        let line = job_row_line(
            theme,
            &jobs[selected],
            true,
            name_width,
            inner.width,
            &app.labels,
        );
        frame.render_widget(Paragraph::new(line), inner);
        return;
    }
    let active: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| matches!(job.phase, Phase::Running | Phase::Uncertain))
        .map(|(index, _)| index)
        .collect();
    let queued: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| matches!(job.phase, Phase::Queued))
        .map(|(index, _)| index)
        .collect();
    let recent: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| !matches!(job.phase, Phase::Running | Phase::Uncertain | Phase::Queued))
        .map(|(index, _)| index)
        .collect();
    let mut items = Vec::new();
    for (label, accent, indices) in [
        ("ACTIVE", CardAccent::Active, &active),
        ("QUEUE", CardAccent::Queue, &queued),
        ("RECENT", CardAccent::Recent, &recent),
    ] {
        if indices.is_empty() {
            continue;
        }
        items.push(RowItem::Section(label, indices.len(), accent));
        for &index in indices {
            items.push(RowItem::Job(index));
        }
    }
    let show_header = inner.height >= 3;
    let header_h = if show_header { 1 } else { 0 };
    let list_capacity = usize::from(inner.height - header_h);
    let selected_row = app.selected.and_then(|selected| {
        items
            .iter()
            .position(|item| matches!(item, RowItem::Job(index) if *index == selected))
    });
    let anchor = selected_row.map(|row| {
        if row > 0 && matches!(&items[row - 1], RowItem::Section(..)) {
            row - 1
        } else {
            row
        }
    });
    adjust_list_window(
        &mut app.list_scroll,
        selected_row,
        anchor,
        items.len(),
        list_capacity,
    );
    let start = app.list_scroll.min(items.len());
    let end = (start + list_capacity).min(items.len());
    let name_width = job_name_width(inner.width);
    if show_header {
        let header_area = Rect::new(inner.x, inner.y, inner.width, 1);
        frame.render_widget(
            Paragraph::new(job_header_line(theme, name_width, app.labels.visible())),
            header_area,
        );
    }
    let list_area = Rect::new(
        inner.x,
        inner.y + header_h,
        inner.width,
        inner.height - header_h,
    );
    let mut lines = Vec::new();
    if start < end {
        for item in &items[start..end] {
            match item {
                RowItem::Section(label, count, accent) => {
                    let text = format!(" ▸ {label} · {count} ");
                    let used = text.chars().count();
                    let mut spans = vec![Span::styled(text, accent.style(theme))];
                    let fill = usize::from(inner.width).saturating_sub(used);
                    if fill > 0 {
                        spans.push(Span::styled("─".repeat(fill), theme.slate_dim()));
                    }
                    lines.push(Line::from(spans));
                }
                RowItem::Job(index) => {
                    if let Some(job) = jobs.get(*index) {
                        let selected = app.selected == Some(*index);
                        lines.push(job_row_line(
                            theme,
                            job,
                            selected,
                            name_width,
                            inner.width,
                            &app.labels,
                        ));
                    }
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), list_area);
}

fn render_tiny(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let theme = app.theme;
    let mut lines = Vec::new();
    let brand_text = if app.demo {
        format!("▂▄▆█ {} {} DEMO", crate::brand::NAME, crate::brand::VERSION)
    } else {
        format!("▂▄▆█ {} {}", crate::brand::NAME, crate::brand::VERSION)
    };
    lines.push(Line::from(Span::styled(brand_text, theme.cyan_bold())));
    let host = app
        .pinned_host
        .as_deref()
        .map(short_host)
        .unwrap_or_else(|| "connecting".to_owned());
    let (draining, active, queued, uncertain, total) = summary(app);
    let mode = if draining {
        "▼ draining"
    } else {
        "▲ accepting"
    };
    let mode_style = if draining {
        theme.amber_bold()
    } else {
        theme.mint_bold()
    };
    if usize::from(area.width) >= host.chars().count() + mode.chars().count() + 7 {
        lines.push(Line::from(vec![
            Span::styled(" host ".to_owned(), theme.muted()),
            Span::styled(host, theme.mint_bold()),
            Span::raw("  "),
            Span::styled(mode.to_owned(), mode_style),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            format!("host {host} {mode}"),
            mode_style,
        )));
    }
    lines.push(Line::from(format!("● {active} running  ○ {queued} queued")));
    lines.push(Line::from(format!(
        "◐ {uncertain} uncertain  total {total}"
    )));
    if let Some(why) = &app.why {
        lines.push(Line::from(format!(
            "Job {} {}MiB {}",
            why.job.id,
            format_mib(why.job.bytes),
            phase_display(&why.job.phase)
        )));
        if let Some(decision) = &why.decision {
            lines.push(Line::from(format!(
                "Blockers: {}",
                decision_blockers(decision)
            )));
            lines.push(Line::from(format!(
                "Budget: {} MiB",
                format_mib(decision.budget)
            )));
        }
    } else if let Some(status) = &app.status
        && let Some(job) = app.selected.and_then(|index| status.jobs.get(index))
    {
        lines.push(Line::from(format!(
            "Job {} {}MiB {}",
            job.id,
            format_mib(job.bytes),
            phase_display(&job.phase)
        )));
    }
    if let Some(doctor) = &app.doctor {
        let health = if doctor.degraded {
            "Degraded"
        } else {
            "Healthy"
        };
        let style = if doctor.degraded {
            theme.amber_bold()
        } else {
            theme.mint_bold()
        };
        lines.push(Line::from(Span::styled(health.to_owned(), style)));
    }
    if let Some(count) = app.diagnostic_view.warning_external_count() {
        let plural = if count == 1 { "" } else { "s" };
        lines.push(Line::from(Span::styled(
            format!("⚠ {count} external build{plural}"),
            theme.amber_bold(),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_details(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let bordered = area.width >= 12 && area.height >= 3;
    let inner = if bordered {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border())
            .title(Line::from(Span::styled(
                " Selected job ",
                theme.cyan_bold(),
            )));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = inset_h(inner, 1);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let lines = detail_lines(app);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_rows = u16::try_from(paragraph.line_count(content.width)).unwrap_or(u16::MAX);
    let visible = content.height.max(1);
    let max_scroll = total_rows.saturating_sub(visible);
    app.detail_max_scroll = max_scroll;
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let scroll = app.detail_scroll;
    let paragraph = paragraph.scroll((scroll, 0));
    frame.render_widget(paragraph, content);
}

fn detail_lines(app: &App) -> Vec<Line<'static>> {
    let theme = app.theme;
    let mut lines = Vec::new();

    render_selected_lines(app, &mut lines);
    append_active_usage(app, &mut lines);
    if let Some(job) = app.selected.and_then(|i| app.status.as_ref()?.jobs.get(i))
        && let Some(row) = app.labels.get(job.ticket)
        && !matches!(row.worktree.as_str(), "unknown" | "conflict")
    {
        lines.push(Line::styled(
            format!("Rename · puffkip alias {} worktree NAME --yes", job.ticket),
            theme.cyan(),
        ));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "e agents · d diagnostics · ? help".to_owned(),
        theme.slate(),
    )));
    lines
}

fn rss_utilization_bp(actual: Option<u64>, reserved: u64) -> Option<u64> {
    let actual = actual?;
    if reserved == 0 {
        return None;
    }
    let bp = u128::from(actual) * 10_000 / u128::from(reserved);
    Some(bp.min(u128::from(u64::MAX)) as u64)
}

fn rss_utilization_line(
    theme: Theme,
    reserved_bytes: u64,
    usage: Option<&JobUsage>,
) -> Line<'static> {
    let actual = usage.and_then(|usage| usage.rss_bytes);
    let actual_text = actual
        .map(|bytes| {
            if bytes < MIB {
                format_bytes(bytes)
            } else {
                format_mib(bytes)
            }
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let percent = rss_utilization_bp(actual, reserved_bytes)
        .map(format_bp_percent)
        .unwrap_or_else(|| "unknown".to_owned());
    Line::from(vec![
        Span::styled("RSS utilization: ".to_owned(), theme.muted()),
        Span::styled(
            format!(
                "{actual_text} / {} MiB reserved",
                format_mib(reserved_bytes)
            ),
            theme.text_bold(),
        ),
        Span::styled(" · ".to_owned(), theme.muted()),
        Span::styled(percent, theme.text_bold()),
    ])
}

fn push_usage_lines(theme: Theme, usage: &JobUsage, lines: &mut Vec<Line<'static>>) {
    let tree = Line::from(vec![
        Span::styled("Usage tree: CPU ".to_owned(), theme.muted()),
        Span::styled(format_optional_bp(usage.cpu_bp), theme.text_bold()),
        Span::styled(" · RSS ".to_owned(), theme.muted()),
        Span::styled(format_optional_bytes(usage.rss_bytes), theme.text_bold()),
    ]);
    let root = Line::from(vec![
        Span::styled("Usage root: CPU ".to_owned(), theme.muted()),
        Span::styled(format_optional_bp(usage.root_cpu_bp), theme.text_bold()),
        Span::styled(" · RSS ".to_owned(), theme.muted()),
        Span::styled(
            format_optional_bytes(usage.root_rss_bytes),
            theme.text_bold(),
        ),
    ]);
    lines.push(tree);
    lines.push(root);
}

fn append_active_usage(app: &App, lines: &mut Vec<Line<'static>>) {
    let Some(status) = &app.status else {
        return;
    };
    let selected_ticket = app
        .selected
        .and_then(|index| status.jobs.get(index))
        .map(|job| job.ticket);
    let entries: Vec<(&Job, &JobUsage)> = status
        .jobs
        .iter()
        .filter(|job| matches!(job.phase, Phase::Running | Phase::Uncertain))
        .filter(|job| Some(job.ticket) != selected_ticket)
        .filter_map(|job| {
            app.diagnostic_view
                .usage_for(job.ticket)
                .map(|usage| (job, usage))
        })
        .collect();
    if entries.is_empty() {
        return;
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Active job usage".to_owned(),
        app.theme.mint_bold(),
    )));
    for (job, usage) in entries {
        lines.push(Line::from(vec![
            Span::styled(format!("  {}  ", job.id), app.theme.cyan_bold()),
            Span::styled("tree CPU ".to_owned(), app.theme.muted()),
            Span::styled(format_optional_bp(usage.cpu_bp), app.theme.text_bold()),
            Span::styled(" · RSS ".to_owned(), app.theme.muted()),
            Span::styled(
                format_optional_bytes(usage.rss_bytes),
                app.theme.text_bold(),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("    root CPU ".to_owned(), app.theme.muted()),
            Span::styled(format_optional_bp(usage.root_cpu_bp), app.theme.text_bold()),
            Span::styled(" · RSS ".to_owned(), app.theme.muted()),
            Span::styled(
                format_optional_bytes(usage.root_rss_bytes),
                app.theme.text_bold(),
            ),
        ]));
    }
}

fn render_selected_lines(app: &App, lines: &mut Vec<Line<'static>>) {
    let theme = app.theme;
    let Some(status) = &app.status else {
        lines.push(Line::from(Span::styled(
            "Waiting for status...".to_owned(),
            theme.muted(),
        )));
        return;
    };
    let Some(index) = app.selected else {
        lines.push(Line::from("No job selected."));
        if status.jobs.is_empty() {
            lines.push(Line::from(Span::styled(
                "Nothing is queued or running — host is clear.".to_owned(),
                theme.muted(),
            )));
        }
        return;
    };
    let Some(listed) = status.jobs.get(index) else {
        lines.push(Line::from("Selected job is no longer listed."));
        return;
    };
    if let Some(clock) = app.labels.elapsed(listed) {
        let text = if listed.phase == Phase::Queued {
            format!("Wait {clock}")
        } else {
            let wait = app
                .labels
                .waited(listed)
                .unwrap_or_else(|| "unknown".into());
            format!("Elapsed {clock}  ·  Wait {wait}")
        };
        lines.push(Line::styled(text, theme.mint_bold()));
    }
    if let Some(row) = app.labels.get(listed.ticket) {
        lines.push(Line::styled(row.source.clone(), theme.cyan_bold()));
        lines.push(Line::from(format!(
            "Worktree {}  ·  Branch {}",
            row.worktree, row.branch
        )));
        lines.push(Line::from(format!(
            "Project {}  ·  Session {}",
            row.project, row.session
        )));
        if !row.work.is_empty() {
            lines.push(Line::styled(
                format!("Work  {}", row.work),
                theme.mint_bold(),
            ));
        }
    }
    if let Some(why) = &app.why
        && why.id == listed.id
    {
        let job = &why.job;
        if let Some(t) = job.duplicate_of {
            lines.push(Line::styled(
                format!("Possible duplicate of #{t} · inputs may differ"),
                theme.amber(),
            ));
        }
        lines.push(Line::from(Span::styled(
            format!("Job: {}", job.id),
            theme.mint_bold(),
        )));
        lines.push(Line::from(format!(
            "Ticket: {}   Status: {}",
            job.ticket,
            phase_display(&job.phase)
        )));
        lines.push(Line::from(format!(
            "Reservation: {} MiB",
            format_mib(job.bytes)
        )));
        if let Some(usage) = app.diagnostic_view.usage_for(job.ticket) {
            push_usage_lines(app.theme, usage, lines);
        }
        match &why.decision {
            Some(decision) => {
                lines.push(Line::from(format!(
                    "Outcome: {}",
                    outcome_label(decision.outcome)
                )));
                lines.push(Line::from(Span::styled(
                    format!("Blockers: {}", decision_blockers(decision)),
                    theme.amber(),
                )));
                if decision.outcome == Outcome::Wait && !decision.reasons.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("Wait reason: {}", decision_blockers(decision)),
                        theme.amber(),
                    )));
                }
                for reason in &decision.reasons {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  · {}",
                            specific_reason(decision, *reason)
                                .unwrap_or_else(|| reason_explanation(*reason))
                        ),
                        theme.muted(),
                    )));
                }
                lines.push(Line::from(format!(
                    "Budget: {} MiB",
                    format_mib(decision.budget)
                )));
                lines.push(Line::from(format!(
                    "Pending growth: {} MiB",
                    format_mib(decision.pending_growth)
                )));
                if let Some(e) = &decision.evidence {
                    if let Some(f) = &e.forecast {
                        lines.push(Line::styled(f.summary(), theme.cyan_bold()));
                    }
                    if let Some(max) = e.configured_limit
                        && max != e.limit
                    {
                        lines.push(Line::from(format!(
                            "Ceiling {max} · {}",
                            e.slot_reason.as_deref().unwrap_or("unknown")
                        )));
                    }
                    lines.push(Line::from(format!(
                        "Slots {} / {} · head #{}",
                        e.active, e.limit, e.head
                    )));
                    lines.push(Line::from(format!(
                        "Available {} · margin {} MiB",
                        format_optional_bytes(e.available),
                        format_mib(e.margin)
                    )));
                    lines.push(Line::from(format!(
                        "CPU {} · sample {}",
                        format_optional_bp(e.cpu_bp),
                        e.age_ms.map_or("unknown".into(), |age| format!("{age} ms"))
                    )));
                    if let Some(reason) = &e.prevention {
                        let wait = e
                            .cooldown_ms
                            .map_or(" · inspect prevention status".into(), |ms| {
                                format!(" · {} s left", ms.div_ceil(1000))
                            });
                        lines.push(Line::from(format!("{}{}", reason.replace('_', " "), wait)));
                    }
                    if e.uncertain {
                        lines.push(Line::from("Uncertain job · verify before recovery"));
                    }
                    if let Some(f) = &e.fairness {
                        lines.push(Line::from(format!(
                            "Fair · passed {}/{} · waited {}/{} s{}",
                            f.passes,
                            f.max_passes,
                            f.wait_ms / 1000,
                            f.aging_ms / 1000,
                            if f.protected { " · protected" } else { "" }
                        )));
                    }
                    if e.adaptive {
                        lines.push(Line::from(format!(
                            "Adaptive · CPU {} · passes {}/{}",
                            if e.cpu_blocked { "blocked" } else { "open" },
                            e.bypasses,
                            e.bypass_limit
                        )));
                        lines.push(Line::from(format!(
                            "Private credit {} MiB{}",
                            format_mib(e.credited_bytes),
                            if e.backfill {
                                " · small job may pass"
                            } else {
                                ""
                            }
                        )));
                    }
                    if let Some(reason) = &e.pressure {
                        lines.push(Line::from(reason.replace('_', " ")));
                    }
                }
            }
            None => lines.push(Line::from(Span::styled(
                "Decision: no admission decision (job is not queued)".to_owned(),
                theme.muted(),
            ))),
        }
        lines.push(rss_utilization_line(
            app.theme,
            job.bytes,
            app.diagnostic_view.usage_for(job.ticket),
        ));
    } else if let Some(error) = &app.why_error {
        lines.push(Line::from(Span::styled(
            format!("Job: {}", listed.id),
            theme.mint_bold(),
        )));
        lines.push(Line::from(Span::styled(
            format!("Why unavailable: {error}"),
            theme.amber(),
        )));
        lines.push(Line::from(format!(
            "Ticket: {}   Status: {}",
            listed.ticket,
            phase_display(&listed.phase)
        )));
        lines.push(Line::from(format!(
            "Reservation: {} MiB",
            format_mib(listed.bytes)
        )));
        if let Some(usage) = app.diagnostic_view.usage_for(listed.ticket) {
            push_usage_lines(app.theme, usage, lines);
        }
        lines.push(rss_utilization_line(
            app.theme,
            listed.bytes,
            app.diagnostic_view.usage_for(listed.ticket),
        ));
    } else {
        lines.push(Line::from(Span::styled(
            "Loading why...".to_owned(),
            theme.muted(),
        )));
        lines.push(Line::from(Span::styled(
            format!("Job: {}", listed.id),
            theme.mint_bold(),
        )));
        lines.push(Line::from(format!(
            "Ticket: {}   Status: {}",
            listed.ticket,
            phase_display(&listed.phase)
        )));
        lines.push(Line::from(format!(
            "Reservation: {} MiB",
            format_mib(listed.bytes)
        )));
        if let Some(usage) = app.diagnostic_view.usage_for(listed.ticket) {
            push_usage_lines(app.theme, usage, lines);
        }
        lines.push(rss_utilization_line(
            app.theme,
            listed.bytes,
            app.diagnostic_view.usage_for(listed.ticket),
        ));
    }
}

fn render_diagnostics(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let bordered = area.width >= 12 && area.height >= 3;
    let inner = if bordered {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border())
            .title(Line::from(Span::styled(" Diagnostics ", theme.cyan_bold())));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = inset_h(inner, 1);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        "HOST & MEASUREMENTS".to_owned(),
        theme.mint_bold(),
    )));
    let mut host_spans = Vec::new();
    if let Some(host) = app.pinned_host.as_deref() {
        host_spans.push(Span::styled("Host: ".to_owned(), theme.muted()));
        host_spans.push(Span::styled(host.to_owned(), theme.text()));
    } else {
        host_spans.push(Span::styled("Host: connecting".to_owned(), theme.muted()));
    }
    host_spans.push(Span::styled("  ·  ".to_owned(), theme.slate()));
    host_spans.push(Span::styled(
        format!("CLI version: {}", crate::brand::VERSION),
        theme.text(),
    ));
    host_spans.push(Span::styled("  ·  ".to_owned(), theme.slate()));
    let daemon_version = app.diagnostic_view.daemon_version_label();
    let daemon_text = if app.diagnostic_view.version_mismatch() {
        format!(
            "Daemon version: {daemon_version} (differs from CLI {})",
            crate::brand::VERSION
        )
    } else {
        format!("Daemon version: {daemon_version}")
    };
    let daemon_style = if app.diagnostic_view.version_mismatch() {
        theme.amber_bold()
    } else {
        theme.text()
    };
    host_spans.push(Span::styled(daemon_text, daemon_style));
    lines.push(Line::from(host_spans));
    match &app.doctor {
        Some(doctor) => {
            let degraded = if doctor.degraded { "yes" } else { "no" };
            let style = if doctor.degraded {
                theme.amber_bold()
            } else {
                theme.mint_bold()
            };
            let memory = match doctor.available {
                Some(bytes) => format!("Memory available: {} MiB", format_mib(bytes)),
                None => "Memory available: unknown".to_owned(),
            };
            let mut first = vec![
                Span::styled(format!("Degraded: {degraded}"), style),
                Span::styled("  ·  ".to_owned(), theme.slate()),
                Span::styled(memory, theme.text()),
            ];
            if let Some(total) = app.metrics.total_bytes {
                first.push(Span::styled("  ·  ".to_owned(), theme.slate()));
                first.push(Span::styled(
                    format!("Total memory: {} MiB", format_mib(total)),
                    theme.text(),
                ));
            }
            lines.push(Line::from(first));
            if doctor.diagnostics.is_empty() {
                lines.push(Line::from("Diagnostics: none"));
            }
            let mut second = Vec::new();
            if let Some(mib) = app.metrics.protected_mib {
                second.push(Span::styled(
                    format!("Protected margin: {mib} MiB"),
                    theme.text(),
                ));
            }
            if let Some(closed) = app.metrics.pressure_closed {
                if !second.is_empty() {
                    second.push(Span::styled("  ·  ".to_owned(), theme.slate()));
                }
                let text = if closed {
                    "Pressure: closed"
                } else {
                    "Pressure: open"
                };
                let style = if closed {
                    theme.amber_bold()
                } else {
                    theme.mint_bold()
                };
                second.push(Span::styled(text.to_owned(), style));
            }
            if let Some(ms) = app.metrics.sample_age {
                if !second.is_empty() {
                    second.push(Span::styled("  ·  ".to_owned(), theme.slate()));
                }
                second.push(Span::styled(format!("Sample age: {ms} ms"), theme.text()));
            }
            if !second.is_empty() {
                lines.push(Line::from(second));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "SYSTEM & SWAP".to_owned(),
                theme.mint_bold(),
            )));
            let scan = app.diagnostic_view.process_scan;
            let scan_style = match scan {
                ProcessScan::Complete => theme.mint(),
                ProcessScan::Partial => theme.amber_bold(),
                ProcessScan::Unknown => theme.muted(),
            };
            let external_style = if app.diagnostic_view.has_external_builds() {
                theme.amber_bold()
            } else {
                theme.text()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("Process scan: {}", scan.label()), scan_style),
                Span::styled("  ·  ".to_owned(), theme.slate()),
                Span::styled(
                    format!(
                        "External builds: {}",
                        app.diagnostic_view.external_count_label()
                    ),
                    external_style,
                ),
                Span::styled("  ·  ".to_owned(), theme.slate()),
                Span::styled(
                    format!(
                        "Agents reported: {}   External entries: {}",
                        app.diagnostic_view.agents.len(),
                        app.diagnostic_view.externals.len()
                    ),
                    theme.text(),
                ),
            ]));
            lines.push(Line::from(format!(
                "Swap total: {}  ·  Swap free: {}  ·  Swap out: {}",
                format_optional_bytes(app.diagnostic_view.swap_total_bytes),
                format_optional_bytes(app.diagnostic_view.swap_free_bytes),
                format_optional_rate(app.diagnostic_view.swapout_bytes_per_sec)
            )));
            if let Some(pressure) = app.metrics.native_pressure {
                lines.push(Line::from(format!(
                    "CPU: {}  ·  Load 1/5/15: {} {} {}  ·  macOS pressure: notify {} · sysctl {}",
                    format_optional_bp(app.metrics.cpu_bp),
                    format_optional_centi(app.metrics.load1),
                    format_optional_centi(app.metrics.load5),
                    format_optional_centi(app.metrics.load15),
                    pressure.notification_label(),
                    pressure.sysctl_label()
                )));
            } else {
                lines.push(Line::from(format!(
                    "CPU: {}  ·  Load 1/5/15: {} {} {}  ·  PSI CPU/memory/IO: {} / {} / {}",
                    format_optional_bp(app.metrics.cpu_bp),
                    format_optional_centi(app.metrics.load1),
                    format_optional_centi(app.metrics.load5),
                    format_optional_centi(app.metrics.load15),
                    format_optional_bp(app.metrics.psi_cpu_bp),
                    format_optional_bp(app.metrics.psi_memory_bp),
                    format_optional_bp(app.metrics.psi_io_bp)
                )));
            }
            if app.diagnostic_view.has_external_builds() {
                lines.push(Line::from(Span::styled(
                    "  ⚠ external builds detected — press e for details".to_owned(),
                    theme.amber_bold(),
                )));
            }
            lines.push(Line::from(""));
            if let Some(mode) = doctor
                .diagnostics
                .iter()
                .find(|line| line.starts_with("learning="))
            {
                lines.push(Line::from(Span::styled(
                    "RESERVATION LEARNING",
                    theme.mint_bold(),
                )));
                lines.push(Line::from(mode.replace("learning=", "Mode · ")));
                for row in doctor
                    .diagnostics
                    .iter()
                    .filter(|s| s.starts_with("learned="))
                {
                    lines.push(Line::from(
                        row.replace("learned=", "")
                            .replace("p90_mib=", "P90 MiB ")
                            .replace("recommend_mib=", "safe MiB "),
                    ));
                }
                lines.push(Line::from(
                    "Inspect evidence with puffkip learning show PROFILE",
                ));
            }
            if !doctor.diagnostics.is_empty() {
                lines.push(Line::from(Span::styled(
                    "RAW DIAGNOSTICS".to_owned(),
                    theme.mint_bold(),
                )));
                lines.push(Line::from("Diagnostics:"));
                for diagnostic in &doctor.diagnostics {
                    lines.push(Line::from(format!("- {diagnostic}")));
                }
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "ACTIVE JOB USAGE".to_owned(),
                theme.mint_bold(),
            )));
            if app.diagnostic_view.usages.is_empty() {
                lines.push(Line::from(Span::styled(
                    "No active job usage reported.".to_owned(),
                    theme.muted(),
                )));
            } else {
                for usage in &app.diagnostic_view.usages {
                    let name = app
                        .status
                        .as_ref()
                        .and_then(|status| {
                            status.jobs.iter().find(|job| job.ticket == usage.ticket)
                        })
                        .map(|job| job.id.clone());
                    let label = name
                        .map(|name| format!("#{} {name}", usage.ticket))
                        .unwrap_or_else(|| format!("#{}", usage.ticket));
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {label}: "), theme.cyan_bold()),
                        Span::styled("tree CPU ".to_owned(), theme.muted()),
                        Span::styled(format_optional_bp(usage.cpu_bp), theme.text()),
                        Span::styled(" · RSS ".to_owned(), theme.muted()),
                        Span::styled(format_optional_bytes(usage.rss_bytes), theme.text()),
                        Span::styled("  ·  root CPU ".to_owned(), theme.muted()),
                        Span::styled(format_optional_bp(usage.root_cpu_bp), theme.text()),
                        Span::styled(" · RSS ".to_owned(), theme.muted()),
                        Span::styled(format_optional_bytes(usage.root_rss_bytes), theme.text()),
                    ]));
                }
            }
        }
        None => lines.push(Line::from(Span::styled(
            "Waiting for doctor...".to_owned(),
            theme.muted(),
        ))),
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "d close diagnostics  ·  PgUp/PgDn scroll  ·  ? help".to_owned(),
        theme.slate(),
    )));
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_rows = u16::try_from(paragraph.line_count(content.width)).unwrap_or(u16::MAX);
    let visible = content.height.max(1);
    let max_scroll = total_rows.saturating_sub(visible);
    app.diagnostics_max_scroll = max_scroll;
    if app.diagnostics_scroll > max_scroll {
        app.diagnostics_scroll = max_scroll;
    }
    let scroll = app.diagnostics_scroll;
    let paragraph = paragraph.scroll((scroll, 0));
    frame.render_widget(paragraph, content);
}

fn launcher_label(agent: &AgentInfo) -> &'static str {
    match (agent.herdr == "yes", agent.orca) {
        (true, true) => "Herdr/Orca",
        (true, false) => "Herdr",
        (false, true) => "Orca",
        (false, false) => "unknown",
    }
}

fn launcher_remedy(agent: &AgentInfo) -> String {
    let name = &agent.name;
    if agent.path == "covered" {
        return "verified PATH".to_string();
    }
    let launch = if agent.herdr == "yes" {
        format!("puffkip herdr run -- {name}")
    } else {
        format!("puffkip agent -- {name}")
    };
    let check = if agent.orca {
        format!("IDE script · puffkip launcher {name}")
    } else {
        format!("verify · puffkip herdr check -- {name}")
    };
    format!("new session · {launch} · {check}")
}

fn render_agents(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let bordered = area.width >= 12 && area.height >= 3;
    let inner = if bordered {
        let mut title = vec![Span::styled(
            " Agents & external builds ",
            theme.cyan_bold(),
        )];
        if area.width >= 56 {
            title.push(Span::styled("· doctor detail ", theme.muted()));
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border())
            .title(Line::from(title));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = inset_h(inner, 1);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let mut lines = Vec::new();
    {
        let view = &app.diagnostic_view;
        if app.demo {
            lines.push(Line::from(Span::styled(
                "DEMO · synthetic agents and external builds — not live process data".to_owned(),
                theme.amber_bold(),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "Live local process scan while open · read-only.".to_owned(),
                theme.muted(),
            )));
        }
        lines.push(Line::from(Span::styled(
            "e close details  ·  PgUp/PgDn scroll  ·  ? help",
            theme.slate(),
        )));
        lines.push(Line::from(Span::styled(
            "PROCESS & VERSIONS".to_owned(),
            theme.mint_bold(),
        )));
        let scan = view.process_scan;
        let scan_style = match scan {
            ProcessScan::Complete => theme.mint(),
            ProcessScan::Partial => theme.amber_bold(),
            ProcessScan::Unknown => theme.muted(),
        };
        let external_style = if view.has_external_builds() {
            theme.amber_bold()
        } else {
            theme.text()
        };
        lines.push(Line::from(vec![
            Span::styled("Process scan: ".to_owned(), theme.muted()),
            Span::styled(scan.label().to_owned(), scan_style),
            Span::styled("  ·  External builds: ".to_owned(), theme.muted()),
            Span::styled(view.external_count_label(), external_style),
        ]));
        let daemon_text = if view.version_mismatch() {
            format!(
                "CLI version: {}  ·  Daemon version: {} (differs from CLI)",
                crate::brand::VERSION,
                view.daemon_version_label()
            )
        } else {
            format!(
                "CLI version: {}  ·  Daemon version: {}",
                crate::brand::VERSION,
                view.daemon_version_label()
            )
        };
        lines.push(Line::from(Span::styled(
            daemon_text,
            if view.version_mismatch() {
                theme.amber_bold()
            } else {
                theme.text()
            },
        )));
        lines.push(Line::from(vec![
            Span::styled("Swap ".to_owned(), theme.muted()),
            Span::styled(swap_summary(view), theme.text()),
        ]));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "EXTERNAL BUILDS".to_owned(),
            theme.mint_bold(),
        )));
        if view.externals.is_empty() {
            let message = match view.external_builds {
                Some(0) => "No external builds detected.",
                Some(_) => "External builds detected; per-build details unavailable.",
                None => "External build details unavailable.",
            };
            lines.push(Line::from(Span::styled(
                message.to_owned(),
                if view.has_external_builds() {
                    theme.amber_bold()
                } else {
                    theme.muted()
                },
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "Check PATH · launch new agents with puffkip agent",
                theme.amber(),
            )));
            for build in &view.externals {
                let rss = build
                    .rss_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "unknown".to_owned());
                lines.push(Line::from(vec![
                    Span::styled("  • ".to_owned(), theme.amber()),
                    Span::styled(build.name.clone(), theme.text_bold()),
                    Span::styled("  ·  RSS ".to_owned(), theme.muted()),
                    Span::styled(rss, theme.text()),
                    Span::styled("  ·  agent ".to_owned(), theme.muted()),
                    Span::styled(build.agent.clone(), theme.text()),
                ]));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "AGENT PATH COVERAGE".to_owned(),
            theme.mint_bold(),
        )));
        if !app.agent_summary.is_empty() {
            for line in &app.agent_summary {
                let style = if line.starts_with("Agent ") {
                    theme.cyan_bold()
                } else if line.starts_with("- ") {
                    theme.amber()
                } else {
                    theme.text()
                };
                lines.push(Line::styled(line.clone(), style));
            }
            lines.push(Line::from(""));
            lines.push(Line::styled(
                "New sessions · replace AGENT with codex, claude, opencode or agy",
                theme.cyan_bold(),
            ));
            lines.push(Line::from("  Herdr     puffkip herdr run -- AGENT"));
            lines.push(Line::from("  Orca/CLI  puffkip agent -- AGENT"));
            lines.push(Line::from(
                "  PATH      puffkip shims path   ·   place this directory first",
            ));
        } else if view.agents.is_empty() {
            lines.push(Line::from(Span::styled(
                "No agent coverage reported.".to_owned(),
                theme.muted(),
            )));
        }
        if !view.agents.is_empty() {
            let gaps = view.path_gaps();
            if !gaps.is_empty() {
                let details = path_gap_details(&gaps).join(" · ");
                lines.push(Line::from(Span::styled(
                    format!(
                        "  ⚠ {} agent PATH missing or broken: {details} — check coverage below",
                        gaps.len()
                    ),
                    theme.amber_bold(),
                )));
            }
            if !app.agent_summary.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "OBSERVED AGENT PROCESSES".to_owned(),
                    theme.mint_bold(),
                )));
            }
            for agent in &view.agents {
                let path_style = if agent.path == "covered" {
                    theme.mint()
                } else if matches!(agent.path.as_str(), "missing" | "broken") {
                    theme.amber_bold()
                } else {
                    theme.amber()
                };
                let herdr_style = if agent.herdr == "yes" {
                    theme.mint()
                } else {
                    theme.muted()
                };
                let orca_style = if agent.orca {
                    theme.mint()
                } else {
                    theme.muted()
                };
                let session_style = if agent.session.is_some() {
                    theme.text_bold()
                } else {
                    theme.muted()
                };
                let session = agent.session.as_deref().unwrap_or("unknown");
                lines.push(Line::from(vec![
                    Span::styled("  • ".to_owned(), theme.cyan()),
                    Span::styled(agent.name.clone(), theme.text_bold()),
                    Span::styled("  ·  session ".to_owned(), theme.muted()),
                    Span::styled(session.to_owned(), session_style),
                    Span::styled("  ·  PATH ".to_owned(), theme.muted()),
                    Span::styled(agent.path.clone(), path_style),
                    Span::styled("  ·  herdr ".to_owned(), theme.muted()),
                    Span::styled(agent.herdr.clone(), herdr_style),
                    Span::styled("  ·  orca ".to_owned(), theme.muted()),
                    Span::styled(if agent.orca { "yes" } else { "no" }.to_owned(), orca_style),
                ]));
                lines.push(Line::from(Span::styled(
                    format!(
                        "    Launcher {} · {}",
                        launcher_label(agent),
                        launcher_remedy(agent)
                    ),
                    theme.slate(),
                )));
            }
        }
    }
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_rows = u16::try_from(paragraph.line_count(content.width)).unwrap_or(u16::MAX);
    let visible = content.height.max(1);
    let max_scroll = total_rows.saturating_sub(visible);
    app.agents_max_scroll = max_scroll;
    if app.agents_scroll > max_scroll {
        app.agents_scroll = max_scroll;
    }
    let scroll = app.agents_scroll;
    let paragraph = paragraph.scroll((scroll, 0));
    frame.render_widget(paragraph, content);
}

fn render_integrations(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let bordered = area.width >= 12 && area.height >= 3;
    let inner = if bordered {
        let mut title = vec![Span::styled(" Integrations ", theme.cyan_bold())];
        if area.width >= 48 {
            title.push(Span::styled("· read-only coverage ", theme.muted()));
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border())
            .title(Line::from(title));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = inset_h(inner, 1);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let mut lines = Vec::new();
    if app.demo {
        lines.push(Line::from(Span::styled(
            "DEMO · synthetic integration status — no live configuration was read".to_owned(),
            theme.amber_bold(),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "Detected on demand. Read-only: nothing is installed, changed or started.".to_owned(),
            theme.muted(),
        )));
    }
    lines.push(Line::from(Span::styled(
        "i close overview  ·  PgUp/PgDn scroll  ·  ? help",
        theme.slate(),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "COVERAGE".to_owned(),
        theme.mint_bold(),
    )));
    if app.integrations_error {
        lines.push(Line::from(Span::styled(
            "Integration status is unavailable right now.".to_owned(),
            theme.amber_bold(),
        )));
        lines.push(Line::from(Span::styled(
            "Close with i and open this overview again to retry.".to_owned(),
            theme.muted(),
        )));
    } else if app.integrations_lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No integration status reported.".to_owned(),
            theme.muted(),
        )));
    } else {
        for line in &app.integrations_lines {
            if line.is_empty() {
                lines.push(Line::from(""));
            } else {
                lines.push(Line::from(vec![
                    Span::styled("  • ".to_owned(), theme.cyan()),
                    Span::styled(line.clone(), theme.text()),
                ]));
            }
        }
    }
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_rows = u16::try_from(paragraph.line_count(content.width)).unwrap_or(u16::MAX);
    let visible = content.height.max(1);
    let max_scroll = total_rows.saturating_sub(visible);
    app.integrations_max_scroll = max_scroll;
    if app.integrations_scroll > max_scroll {
        app.integrations_scroll = max_scroll;
    }
    let scroll = app.integrations_scroll;
    let paragraph = paragraph.scroll((scroll, 0));
    frame.render_widget(paragraph, content);
}

fn specific_reason(decision: &Decision, reason: Reason) -> Option<&'static str> {
    let e = decision.evidence.as_ref()?;
    match reason {
        Reason::Pressure if e.cooldown_ms.is_some() => Some("retry cooldown"),
        Reason::Pressure if e.prevention.is_some() => Some("prevention guard"),
        Reason::Pressure if e.cpu_blocked => Some("CPU gate closed"),
        Reason::BehindHead if e.fairness.is_some() => Some("waiting for session turn"),
        Reason::AtCapacity if e.uncertain => Some("unresolved reservation"),
        _ => None,
    }
}
fn decision_blockers(decision: &Decision) -> String {
    if decision.reasons.is_empty() {
        return "none".to_owned();
    }
    decision
        .reasons
        .iter()
        .map(|reason| specific_reason(decision, *reason).unwrap_or_else(|| reason_label(*reason)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn reason_label(reason: Reason) -> &'static str {
    match reason {
        Reason::MissingSample => "missing sample",
        Reason::StaleSample => "stale sample",
        Reason::Impossible => "impossible request",
        Reason::Pressure => "memory pressure",
        Reason::BehindHead => "behind queue head",
        Reason::AtCapacity => "active limit reached",
        Reason::InsufficientMemory => "insufficient memory",
        Reason::Draining => "draining",
    }
}

fn reason_explanation(reason: Reason) -> &'static str {
    match reason {
        Reason::MissingSample => "no host sample yet",
        Reason::StaleSample => "host sample too old",
        Reason::Impossible => "cannot fit on an idle host",
        Reason::Pressure => "pressure closed to new work",
        Reason::BehindHead => "earlier ticket must clear first",
        Reason::AtCapacity => "active job limit reached",
        Reason::InsufficientMemory => "free memory below reservation",
        Reason::Draining => "host is draining",
    }
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Bypass => "ordinary command (bypass)",
        Outcome::Reject => "rejected",
        Outcome::Wait => "waiting for admission",
        Outcome::Grant => "admitted",
    }
}

fn format_mib(bytes: u64) -> String {
    let whole = bytes / MIB;
    let rem = bytes % MIB;
    if rem == 0 {
        return whole.to_string();
    }
    let tenth = (rem * 10 + MIB / 2) / MIB;
    if tenth >= 10 {
        (whole + 1).to_string()
    } else {
        format!("{whole}.{tenth}")
    }
}

#[cfg(test)]
mod tests {
    use super::theme::{AMBER, CYAN, INK, MINT, PETROL, SLATE, color_enabled};
    use super::*;
    use crate::policy::Outcome;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use std::ffi::OsStr;

    const HOST: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_HOST: &str = "fedcba9876543210fedcba9876543210";

    fn job(id: &str, ticket: u64, mib: u64, phase: Phase) -> Job {
        Job {
            duplicate_of: None,
            id: id.to_owned(),
            ticket,
            bytes: mib * MIB,
            phase,
        }
    }

    struct Fixture {
        host: String,
        jobs: Vec<Job>,
        draining: bool,
        total: usize,
        degraded: bool,
        available: Option<u64>,
        diagnostics: Vec<String>,
        decisions: Vec<(String, Option<Decision>)>,
        doctor_host: Option<String>,
        why_host: Option<String>,
        why_fails: bool,
        requests: Vec<&'static str>,
        doctor_scans: Vec<bool>,
        mutations: usize,
    }

    impl Fixture {
        fn new(jobs: Vec<Job>) -> Self {
            let total = jobs.len();
            Self {
                host: HOST.to_owned(),
                jobs,
                draining: false,
                total,
                degraded: false,
                available: Some(8394 * MIB),
                diagnostics: Vec::new(),
                decisions: Vec::new(),
                doctor_host: None,
                why_host: None,
                why_fails: false,
                requests: Vec::new(),
                doctor_scans: Vec::new(),
                mutations: 0,
            }
        }

        fn with_decision(mut self, id: &str, decision: Option<Decision>) -> Self {
            self.decisions.push((id.to_owned(), decision));
            self
        }

        fn query(&mut self, request: Request, fresh_scan: bool) -> io::Result<Response> {
            match request {
                Request::Status => {
                    self.requests.push("status");
                    Ok(Response {
                        host: self.host.clone(),
                        result: Reply::Status {
                            draining: self.draining,
                            jobs: self.jobs.clone(),
                            total: self.total,
                        },
                    })
                }
                Request::Doctor => {
                    self.requests.push("doctor");
                    self.doctor_scans.push(fresh_scan);
                    Ok(Response {
                        host: self
                            .doctor_host
                            .clone()
                            .unwrap_or_else(|| self.host.clone()),
                        result: Reply::Doctor {
                            degraded: self.degraded,
                            diagnostics: self.diagnostics.clone(),
                            available: self.available,
                        },
                    })
                }
                Request::Why { id } => {
                    self.requests.push("why");
                    let host = self.why_host.clone().unwrap_or_else(|| self.host.clone());
                    if self.why_fails {
                        return Ok(Response {
                            host,
                            result: Reply::Error("synthetic why failure".into()),
                        });
                    }
                    let job = self
                        .jobs
                        .iter()
                        .find(|job| job.id == id)
                        .cloned()
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "unknown synthetic job")
                        })?;
                    let decision = self
                        .decisions
                        .iter()
                        .find(|pair| pair.0.as_str() == id.as_str())
                        .and_then(|pair| pair.1.clone());
                    Ok(Response {
                        host,
                        result: Reply::Job { job, decision },
                    })
                }
                _ => {
                    self.mutations += 1;
                    Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "dashboard attempted mutation",
                    ))
                }
            }
        }
    }

    fn run_refresh(app: &mut App, fixture: &mut Fixture) -> io::Result<()> {
        refresh(
            app,
            &mut |request, fresh_scan| fixture.query(request, fresh_scan),
            true,
        )
    }

    fn run_cycle(app: &mut App, fixture: &mut Fixture, now: Instant) -> io::Result<()> {
        refresh_cycle(
            app,
            &mut |request, fresh_scan| fixture.query(request, fresh_scan),
            now,
        )
    }

    fn run_refresh_why(app: &mut App, fixture: &mut Fixture) -> io::Result<()> {
        refresh_why(app, &mut |request| fixture.query(request, false))
    }

    fn rich_fixture() -> Fixture {
        let mut fixture = Fixture::new(vec![
            job("E41", 1, 6144, Phase::Running),
            job("E42", 2, 5120, Phase::Queued),
            job("E43", 3, 1024, Phase::Uncertain),
            job("E40", 0, 512, Phase::Finished(0)),
        ]);
        fixture.draining = true;
        fixture.degraded = true;
        fixture.available = Some(8394 * MIB);
        fixture.diagnostics = vec![
            "swap_unavailable".to_owned(),
            "sample_stale".to_owned(),
            format!("total_bytes={}", 11671 * MIB),
            "protected=2048 MiB".to_owned(),
            "pressure=closed".to_owned(),
            "sample_ms=184".to_owned(),
            "sample_age=9 ms".to_owned(),
        ];
        fixture.decisions = vec![
            ("E41".to_owned(), None),
            (
                "E42".to_owned(),
                Some(Decision {
                    evidence: None,
                    outcome: Outcome::Wait,
                    reasons: vec![Reason::InsufficientMemory, Reason::BehindHead],
                    pending_growth: 512 * MIB,
                    budget: 2048 * MIB,
                }),
            ),
            ("E43".to_owned(), None),
            ("E40".to_owned(), None),
        ];
        fixture
    }

    fn render_text(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("synthetic test terminal");
        terminal
            .draw(|frame| render(frame, app))
            .expect("synthetic draw");
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..height {
            for x in 0..width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn renders_pinned_host_jobs_why_and_doctor() {
        let mut fixture = rich_fixture();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
        assert_eq!(app.pinned_host.as_deref(), Some(HOST));
        assert_eq!(fixture.requests, vec!["status", "doctor", "why"]);
        assert_eq!(fixture.mutations, 0);
        assert_eq!(app.selected, Some(0));
        assert_eq!(app.history.len(), 1);

        let text = render_text(&mut app, 110, 30);
        assert!(text.contains("▂▄▆█"));
        assert!(text.contains("Puffkip"));
        assert!(text.contains("s Settings"));
        assert!(text.contains(&short_host(HOST)));
        assert!(!text.contains(HOST));
        assert!(!text.contains("swap_unavailable"));
        assert!(!text.contains("sample_stale"));
        assert!(!text.contains("Degraded: yes"));
        assert!(text.contains("▼ draining"));
        assert!(text.contains("● 1 running"));
        assert!(text.contains("○ 1 queued"));
        assert!(text.contains("◐ 1 uncertain"));
        assert!(text.contains("Job"));
        assert!(text.contains("E41"));
        assert!(text.contains("6144"));
        assert!(text.contains("● running"));
        assert!(text.contains("Active"));
        assert!(text.contains("Queue"));
        assert!(text.contains("Recent"));
        assert!(text.contains("Vitals"));
        assert!(text.contains("Degraded"));
        assert!(text.contains("8.20 / 11.40 GiB"));
        assert!(text.contains("2.00 GiB margin"));
        assert!(text.contains("Pressure"));
        assert!(text.contains("closed · 1 closed / 1 sample"));
        assert!(text.contains("age 9 ms"));
        assert!(text.contains("░"));
        assert!(text.contains('█'));

        let outcome = handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(outcome, KeyOutcome::SelectionChanged);
        assert_eq!(app.selected, Some(1));
        assert!(app.why.is_none());
        run_refresh_why(&mut app, &mut fixture).expect("synthetic why refresh");
        assert_eq!(fixture.requests.last(), Some(&"why"));

        let text = render_text(&mut app, 110, 30);
        assert!(text.contains("Job: E42"));
        assert!(text.contains("Ticket: 2   Status: ○ queued"));
        assert!(text.contains("Reservation: 5120 MiB"));
        assert!(!text.contains("bytes)"));
        assert!(text.contains("Blockers: insufficient memory, behind queue head"));
        assert!(text.contains("free memory below reservation"));
        assert!(text.contains("earlier ticket must clear first"));
        assert!(text.contains("Budget: 2048 MiB"));
        assert!(text.contains("Pending growth: 512 MiB"));
        assert!(
            fixture
                .requests
                .iter()
                .all(|request| matches!(*request, "status" | "doctor" | "why"))
        );
        assert_eq!(fixture.mutations, 0);

        let outcome = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        assert_eq!(outcome, KeyOutcome::Refresh);
        assert_eq!(app.overlay, Overlay::Diagnostics);
        let diagnostics = render_text(&mut app, 110, 30);
        assert!(diagnostics.contains("Diagnostics"));
        assert!(diagnostics.contains(&format!("Host: {HOST}")));
        assert!(diagnostics.contains("Degraded: yes"));
        assert!(diagnostics.contains("Memory available: 8394 MiB"));
        assert!(diagnostics.contains("Total memory: 11671 MiB"));
        assert!(diagnostics.contains("Protected margin: 2048 MiB"));
        assert!(diagnostics.contains("Pressure: closed"));
        assert!(diagnostics.contains("Sample age: 9 ms"));
        assert!(diagnostics.contains("- swap_unavailable"));
        assert!(diagnostics.contains("- sample_stale"));
        assert!(diagnostics.contains("- total_bytes="));
        assert!(diagnostics.contains("- pressure=closed"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn small_screens_render_without_panicking() {
        for (width, height) in [
            (80, 24),
            (60, 18),
            (48, 16),
            (40, 12),
            (40, 8),
            (32, 8),
            (24, 6),
            (16, 4),
        ] {
            let mut fixture = rich_fixture();
            let mut app = App::default();
            run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
            let text = render_text(&mut app, width, height);
            assert_eq!(text.lines().count(), usize::from(height));
            if width >= 40 {
                assert!(
                    text.contains(&short_host(HOST)),
                    "short host visible at {width}x{height}"
                );
                assert!(
                    text.contains("draining"),
                    "drain status visible at {width}x{height}"
                );
            }
            if width >= 32 {
                assert!(text.contains("E41"), "job visible at {width}x{height}");
            }
            if width >= 80 {
                assert!(
                    !text.contains(HOST),
                    "full host hidden on main at {width}x{height}"
                );
                assert!(
                    !text.contains("swap_unavailable"),
                    "raw diagnostics hidden on main at {width}x{height}"
                );
            }
        }
        let mut fixture = rich_fixture();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
        let wide = render_text(&mut app, 80, 24);
        assert!(wide.contains(&short_host(HOST)));
        assert!(!wide.contains(HOST));
        assert!(wide.contains("▼ draining"));
        assert!(wide.contains("Selected job"));
        assert!(wide.contains("Degraded"));
        assert!(wide.contains("8.20 / 11.40 GiB"));
        assert!(!wide.contains("swap_unavailable"));
    }

    #[test]
    fn host_changes_are_rejected_without_updating_state() {
        let jobs = vec![
            job("E1", 1, 512, Phase::Queued),
            job("E2", 2, 256, Phase::Running),
        ];
        let mut fixture = Fixture::new(jobs);
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("initial refresh");
        assert_eq!(app.pinned_host.as_deref(), Some(HOST));

        fixture.host = OTHER_HOST.to_owned();
        let before = fixture.requests.len();
        let error = run_refresh(&mut app, &mut fixture).expect_err("status host mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("host mismatch"));
        assert_eq!(fixture.requests.len(), before + 1);
        assert_eq!(app.pinned_host.as_deref(), Some(HOST));
        assert_eq!(app.status.as_ref().map(|s| s.jobs.len()), Some(2));
        assert_eq!(app.why.as_ref().map(|w| w.id.as_str()), Some("E1"));

        fixture.host = HOST.to_owned();
        fixture.doctor_host = Some(OTHER_HOST.to_owned());
        let error = run_refresh(&mut app, &mut fixture).expect_err("doctor host mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(app.pinned_host.as_deref(), Some(HOST));
        assert!(app.doctor.is_some());
        assert_eq!(app.why.as_ref().map(|w| w.id.as_str()), Some("E1"));

        fixture.doctor_host = None;
        fixture.why_host = Some(OTHER_HOST.to_owned());
        let error = run_refresh(&mut app, &mut fixture).expect_err("why host mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(app.pinned_host.as_deref(), Some(HOST));
        assert_eq!(app.why.as_ref().map(|w| w.id.as_str()), Some("E1"));

        let error = run_refresh_why(&mut app, &mut fixture).expect_err("selection why mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(app.pinned_host.as_deref(), Some(HOST));
        assert_eq!(app.why.as_ref().map(|w| w.id.as_str()), Some("E1"));

        let mut unpinned = Fixture::new(vec![job("E1", 1, 512, Phase::Queued)]);
        unpinned.doctor_host = Some(OTHER_HOST.to_owned());
        let mut fresh = App::default();
        let error = run_refresh(&mut fresh, &mut unpinned).expect_err("initial host mismatch");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(fresh.pinned_host.is_none());
        assert!(fresh.status.is_none());
        assert!(fresh.doctor.is_none());
    }

    #[test]
    fn selection_follows_job_id_across_refreshes() {
        let mut fixture = Fixture::new(vec![
            job("E1", 1, 512, Phase::Running),
            job("E2", 2, 512, Phase::Queued),
        ]);
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("initial refresh");
        assert_eq!(app.selected, Some(0));
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        run_refresh_why(&mut app, &mut fixture).expect("selection why");
        assert_eq!(app.selected, Some(1));

        fixture.jobs = vec![
            job("E0", 0, 256, Phase::Finished(0)),
            job("E1", 1, 512, Phase::Running),
            job("E2", 2, 512, Phase::Queued),
        ];
        fixture.total = 3;
        run_refresh(&mut app, &mut fixture).expect("reordered refresh");
        assert_eq!(app.selected, Some(2));
        assert_eq!(app.why.as_ref().map(|w| w.id.as_str()), Some("E2"));

        fixture.jobs = vec![job("E0", 0, 256, Phase::Finished(0))];
        fixture.total = 1;
        run_refresh(&mut app, &mut fixture).expect("fallback refresh");
        assert_eq!(app.selected, Some(0));
        assert_eq!(app.why.as_ref().map(|w| w.id.as_str()), Some("E0"));

        fixture.jobs.clear();
        fixture.total = 0;
        run_refresh(&mut app, &mut fixture).expect("empty refresh");
        assert_eq!(app.selected, None);
        assert!(app.why.is_none());
        assert_eq!(
            handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            KeyOutcome::Unchanged
        );
        let empty = render_text(&mut app, 80, 24);
        assert!(empty.contains("No job selected."));
        assert!(empty.contains("Nothing is queued or running"));
        assert!(empty.contains("Queue is empty"));
    }

    #[test]
    fn list_and_detail_scrolling_follow_the_selection() {
        let jobs: Vec<Job> = (1..=12)
            .map(|n| {
                let phase = if n == 1 {
                    Phase::Running
                } else {
                    Phase::Queued
                };
                job(&format!("J{n:02}"), n, n * 100, phase)
            })
            .collect();
        let mut fixture = Fixture::new(jobs).with_decision(
            "J01",
            Some(Decision {
                evidence: None,
                outcome: Outcome::Wait,
                reasons: vec![Reason::InsufficientMemory],
                pending_growth: 64 * MIB,
                budget: 128 * MIB,
            }),
        );
        fixture.diagnostics = (1..=15)
            .map(|n| format!("synthetic_diag_{n:02}"))
            .collect::<Vec<_>>();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("initial refresh");
        let initial = render_text(&mut app, 48, 16);
        assert!(initial.contains("J01"));
        assert!(!initial.contains("synthetic_diag_15"));
        assert_eq!(app.list_scroll, 0);

        for _ in 0..10 {
            let outcome = handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            assert_eq!(outcome, KeyOutcome::SelectionChanged);
            run_refresh_why(&mut app, &mut fixture).expect("why after move");
            let _ = render_text(&mut app, 48, 16);
        }
        assert_eq!(app.selected, Some(10));
        assert!(app.list_scroll > 0);
        let scrolled = render_text(&mut app, 48, 16);
        assert!(scrolled.contains("J11"));
        assert!(!scrolled.contains("J01"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::Diagnostics);
        let before = render_text(&mut app, 48, 16);
        assert!(!before.contains("synthetic_diag_15"));
        for _ in 0..20 {
            assert_eq!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)
                ),
                KeyOutcome::Unchanged
            );
            let _ = render_text(&mut app, 48, 16);
        }
        assert!(app.diagnostics_scroll > 0);
        let bottom = render_text(&mut app, 48, 16);
        assert_ne!(before, bottom);
        assert!(bottom.contains("synthetic_diag_15"));
        let scrolled_to = app.diagnostics_scroll;
        handle_key(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(app.diagnostics_scroll < scrolled_to);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.detail_scroll, 0);

        for _ in 0..20 {
            handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        }
        let _ = render_text(&mut app, 48, 16);
        assert_eq!(app.selected, Some(0));
        assert_eq!(app.list_scroll, 0);
        assert_eq!(app.detail_scroll, 0);
        assert_eq!(
            handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            KeyOutcome::Unchanged
        );
    }

    #[test]
    fn keyboard_quit_keys_and_why_error_rendering() {
        let quits = [
            (KeyCode::Char('q'), KeyModifiers::NONE),
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ];
        for (code, modifiers) in quits {
            let mut app = App::default();
            assert_eq!(
                handle_key(&mut app, KeyEvent::new(code, modifiers)),
                KeyOutcome::Quit
            );
            assert!(app.quit);
        }
        let mut app = App::default();
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)
            ),
            KeyOutcome::Unchanged
        );
        assert!(!app.quit);

        let mut fixture = Fixture::new(vec![job("E9", 9, 512, Phase::Queued)]);
        fixture.why_fails = true;
        fixture.degraded = false;
        fixture.available = None;
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("refresh with why error");
        assert!(app.why.is_none());
        assert_eq!(app.why_error.as_deref(), Some("synthetic why failure"));
        let text = render_text(&mut app, 90, 24);
        assert!(text.contains("Why unavailable: synthetic why failure"));
        assert!(!text.contains("Degraded: no"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 90, 24);
        assert!(diagnostics.contains("Degraded: no"));
        assert!(diagnostics.contains("Memory available: unknown"));
        assert!(diagnostics.contains("Diagnostics: none"));
        assert!(diagnostics.contains(&format!("Host: {HOST}")));
        assert_eq!(fixture.mutations, 0);
    }

    #[test]
    fn terminal_check_and_formatting_helpers() {
        assert!(terminal_attached(true, true));
        assert!(!terminal_attached(false, true));
        assert!(!terminal_attached(true, false));
        assert!(!terminal_attached(false, false));
        assert_eq!(format_mib(0), "0");
        assert_eq!(format_mib(MIB), "1");
        assert_eq!(format_mib(MIB / 2), "0.5");
        assert_eq!(format_mib(3 * MIB / 2), "1.5");
        assert_eq!(format_mib(64 * MIB), "64");
        assert_eq!(reason_label(Reason::MissingSample), "missing sample");
        assert_eq!(reason_label(Reason::StaleSample), "stale sample");
        assert_eq!(reason_label(Reason::Impossible), "impossible request");
        assert_eq!(reason_label(Reason::Pressure), "memory pressure");
        assert_eq!(reason_label(Reason::BehindHead), "behind queue head");
        assert_eq!(reason_label(Reason::AtCapacity), "active limit reached");
        assert_eq!(
            reason_label(Reason::InsufficientMemory),
            "insufficient memory"
        );
        assert_eq!(reason_label(Reason::Draining), "draining");
        assert_eq!(short_host(HOST), "01234567…");
        assert_eq!(short_host("connecting"), "connecting");
        assert_eq!(outcome_label(Outcome::Wait), "waiting for admission");
        assert!(!reason_explanation(Reason::StaleSample).is_empty());
        assert_eq!(format_gib(0), "0.00");
        assert_eq!(format_gib(GIB), "1.00");
        assert_eq!(format_gib(512 * MIB), "0.50");
        assert_eq!(format_gib(7980 * MIB), "7.79");
        assert_eq!(format_gib(11671 * MIB), "11.40");
        assert_eq!(phase_display(&Phase::Running), "● running");
        assert_eq!(phase_display(&Phase::Queued), "○ queued");
        assert_eq!(phase_display(&Phase::Uncertain), "◐ uncertain");
        assert_eq!(phase_display(&Phase::Finished(0)), "✓ done 0");
        assert_eq!(phase_display(&Phase::Cancelled), "× cancelled");
        assert_eq!(phase_display(&Phase::Rejected), "! rejected");
        let half = Metrics {
            available: Some(8 * MIB),
            total_bytes: Some(16 * MIB),
            ..Metrics::default()
        };
        assert_eq!(memory_bar_fill(half, 20), 10);
        assert_eq!(memory_bar_fill(half, 7), 3);
        assert_eq!(memory_bar_fill(Metrics::default(), 20), 0);
        let zero_total = Metrics {
            available: Some(8 * MIB),
            total_bytes: Some(0),
            ..Metrics::default()
        };
        assert_eq!(memory_bar_fill(zero_total, 20), 0);
    }

    #[test]
    fn demo_snapshot_is_branded_deterministic_and_shows_history() {
        let wide = snapshot(120, 36).expect("synthetic snapshot");
        assert_eq!(wide.lines().count(), 36);
        assert_eq!(wide, snapshot(120, 36).expect("repeat snapshot"));
        assert!(wide.contains("▂▄▆█"));
        assert!(wide.contains("Puffkip"));
        assert!(wide.contains("control room"));
        assert!(wide.contains("DEMO · synthetic"));
        assert!(wide.contains("a17c9e42"));
        assert!(!wide.contains(DEMO_HOST));
        assert!(wide.contains("▲ accepting"));
        assert!(wide.contains("● 1 running"));
        assert!(wide.contains("○ 2 queued"));
        assert!(wide.contains("◐ 1 uncertain"));
        assert!(wide.contains("Active"));
        assert!(wide.contains("Queue"));
        assert!(wide.contains("Recent"));
        assert!(wide.contains("Vitals"));
        assert!(wide.contains("Degraded"));
        assert!(wide.contains("Memory"));
        assert!(wide.contains("7.79 / 11.40 GiB"));
        assert!(wide.contains("2.00 GiB margin"));
        assert!(wide.contains("History"));
        assert!(wide.contains("6.46–8.20 GiB · 14 samples"));
        assert!(wide.contains('█'));
        assert!(wide.contains('░'));
        assert!(wide.contains("Pressure"));
        assert!(wide.contains("Pressure   ████▂▂▂▂▂▂▂▂██"));
        assert!(wide.contains("closed · 6 closed / 14 samples"));
        assert!(wide.contains("age 12 ms"));
        assert!(wide.contains("build-web"));
        assert!(wide.contains("typecheck"));
        assert!(wide.contains("vitest"));
        assert!(wide.contains("docker-compose"));
        assert!(wide.contains("package"));
        assert!(wide.contains("● running"));
        assert!(wide.contains("○ queued"));
        assert!(wide.contains("◐ uncertain"));
        assert!(wide.contains("✓ done 0"));
        assert!(wide.contains("Job: typecheck"));
        assert!(wide.contains("Ticket: 2   Status: ○ queued"));
        assert!(wide.contains("Reservation: 5120 MiB"));
        assert!(wide.contains("Blockers: memory pressure, insufficient memory"));
        assert!(!wide.contains("behind queue head"));
        assert!(wide.contains("pressure closed to new work"));
        assert!(wide.contains("free memory below reservation"));
        assert!(wide.contains("Budget: 2048 MiB"));
        assert!(wide.contains("Pending growth: 512 MiB"));
        assert!(wide.contains("d diagnostics"));
        assert!(wide.contains("? help"));
        assert!(wide.contains("q quit"));
        assert!(wide.contains("s Settings"));
        assert!(!wide.contains("bytes)"));
        assert!(!wide.contains("sample_stale"));
        assert!(!wide.contains("total_bytes="));
        assert!(!wide.contains("pressure=closed"));
        assert!(!wide.contains("Degraded: yes"));
        assert!(!wide.contains("Host: a17c9e42d1b84f06a17c9e42d1b84f06"));

        let compact = snapshot(80, 24).expect("compact snapshot");
        assert_eq!(compact.lines().count(), 24);
        assert!(compact.contains("▂▄▆█"));
        assert!(compact.contains("Puffkip"));
        assert!(compact.contains("DEMO"));
        assert!(compact.contains("a17c9e42"));
        assert!(!compact.contains(DEMO_HOST));
        assert!(compact.contains("▲ accepting"));
        assert!(compact.contains("Vitals"));
        assert!(compact.contains("7.79 / 11.40 GiB"));
        assert!(compact.contains("Pressure"));
        assert!(compact.contains("age 12 ms"));
        assert!(compact.contains("build-web"));
        assert!(compact.contains("typecheck"));
        assert!(compact.contains("vitest"));
        assert!(compact.contains("docker-compose"));
        assert!(compact.contains("package"));
        assert!(compact.contains("Job: typecheck"));
        assert!(compact.contains("Blockers:"));
        assert!(compact.contains("memory pressure"));
        assert!(compact.contains("insufficient memory"));
        assert!(compact.contains("Selected job"));
        assert!(compact.contains("d diagnostics"));
        assert!(compact.contains("? help"));
        assert!(!compact.contains("sample_stale"));
        assert!(!compact.contains("total_bytes="));
        assert_eq!(snapshot(0, 0).expect("empty snapshot"), "");
    }

    #[test]
    fn demo_sequence_is_deterministic_and_preserves_selection() {
        let frames: Vec<DemoFrame> = (0..4).map(demo_frame).collect();
        assert_eq!(frames[0].history.len(), 12);
        assert_eq!(frames[1].history.len(), 13);
        assert_eq!(frames[2].history.len(), 14);
        assert!(!frames[0].pressure_closed);
        assert!(frames[2].pressure_closed);
        assert!(frames[2].degraded);
        assert!(!frames[3].pressure_closed);
        assert_eq!(frames[2].history.len(), 14);
        for (scene, frame) in frames.iter().enumerate() {
            let mut queued: Vec<&Job> = frame
                .jobs
                .iter()
                .filter(|job| matches!(job.phase, Phase::Queued))
                .collect();
            queued.sort_by_key(|job| job.ticket);
            for (index, job) in queued.iter().enumerate() {
                let decision = frame
                    .decisions
                    .iter()
                    .find(|pair| pair.0.as_str() == job.id.as_str())
                    .and_then(|pair| pair.1.as_ref());
                if let Some(decision) = decision {
                    assert_eq!(
                        decision.reasons.contains(&Reason::InsufficientMemory),
                        decision.budget < job.bytes
                    );
                    if index == 0 {
                        assert!(
                            !decision.reasons.contains(&Reason::BehindHead),
                            "queue head {} in scene {scene} cannot be behind itself",
                            job.id
                        );
                    } else {
                        assert!(
                            decision.reasons.contains(&Reason::BehindHead),
                            "non-head {} in scene {scene} should show BehindHead",
                            job.id
                        );
                    }
                }
            }
        }

        let mut app = App::new(Theme::plain());
        app.demo = true;
        let mut source = DemoSource::new();
        source.refresh(&mut app).expect("demo frame 0");
        assert_eq!(app.selected, Some(1));
        assert_eq!(
            app.why.as_ref().map(|w| w.job.id.as_str()),
            Some("typecheck")
        );
        assert_eq!(app.history.len(), 12);
        source.refresh(&mut app).expect("demo frame 1");
        assert_eq!(app.history.len(), 13);
        assert_eq!(app.selected, Some(1));
        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.selected, Some(2));
        source.refresh_why(&mut app).expect("demo why");
        assert_eq!(app.why.as_ref().map(|w| w.job.id.as_str()), Some("vitest"));
        source.refresh(&mut app).expect("demo frame 2");
        assert_eq!(app.selected, Some(2));
        assert_eq!(app.metrics.pressure_closed, Some(true));
        assert_eq!(app.metrics.sample_age, Some(12));
        assert_eq!(app.status.as_ref().map(|s| s.jobs.len()), Some(5));
    }

    #[test]
    fn fish_tracks_real_signals_and_demo_cycle() {
        let mut app = App::new(Theme::plain());
        let mut source = DemoSource::new();
        for expected in [
            Mood::Swimming,
            Mood::Puffy,
            Mood::Alert,
            Mood::Recovering,
            Mood::Drain,
            Mood::Idle,
        ] {
            source.refresh(&mut app).unwrap();
            assert_eq!(mood(&app).0, expected);
            let history = app.history.clone();
            for w in [48, 80, 104, 120] {
                let frame = render_text(&mut app, w, 24);
                if w >= 80 {
                    assert!(frame.contains(mood(&app).1));
                }
            }
            assert_eq!(app.history, history);
        }
        app.metrics.pressure_closed = None;
        assert_eq!(mood(&app).0, Mood::Alert);
        app.metrics.pressure_closed = Some(true);
        assert_eq!(mood(&app).0, Mood::Puffy);
        app.status
            .as_mut()
            .unwrap()
            .jobs
            .push(job("waiting", 1, 100, Phase::Queued));
        assert_eq!(mood(&app).0, Mood::Alert);
        app.status.as_mut().unwrap().draining = true;
        assert_eq!(mood(&app).0, Mood::Drain);
    }

    #[test]
    fn header_uses_terminal_cells_and_age_requires_explicit_evidence() {
        let mut app = App::new(Theme::plain());
        for width in [80, 104, 120] {
            for demo in [false, true] {
                app.demo = demo;
                let line = header_brand_line(&app, width);
                assert_eq!(line.width(), usize::from(width));
                assert!(line.to_string().ends_with(if demo {
                    "DEMO · synthetic"
                } else {
                    "s Settings"
                }));
            }
        }
        assert_eq!(
            Metrics::from_diagnostics(None, &["sample_ms=0".into()]).sample_age,
            None
        );
        assert_eq!(sample_count(1), "1 sample");
        assert!(!snapshot(80, 24).unwrap().contains("SELECTED JOB"));
    }

    #[test]
    fn diagnostics_view_exposes_doctor_details_hidden_from_main() {
        let mut app = App::new(Theme::plain());
        app.demo = true;
        let mut source = DemoSource::new();
        source
            .load(DEMO_SNAPSHOT_SCENE, &mut app)
            .expect("demo state");
        let main = render_text(&mut app, 120, 36);
        assert!(!main.contains(DEMO_HOST));
        assert!(!main.contains("sample_stale"));
        assert!(!main.contains("total_bytes="));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 120, 36);
        assert!(diagnostics.contains("Diagnostics"));
        assert!(diagnostics.contains(&format!("Host: {DEMO_HOST}")));
        assert!(diagnostics.contains("Degraded: yes"));
        assert!(diagnostics.contains("Memory available: 7980 MiB"));
        assert!(diagnostics.contains("Total memory: 11671 MiB"));
        assert!(diagnostics.contains("Protected margin: 2048 MiB"));
        assert!(diagnostics.contains("Pressure: closed"));
        assert!(diagnostics.contains("Sample age: 12 ms"));
        assert!(diagnostics.contains("RAW DIAGNOSTICS"));
        assert!(diagnostics.contains("- sample_stale"));
        assert!(diagnostics.contains("- protected=2048 MiB"));
        assert!(diagnostics.contains("- pressure=closed"));
        assert!(diagnostics.contains("- sample_ms=160"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn doctor_diagnostics_parse_metrics_and_history_is_bounded() {
        let metrics = Metrics::from_diagnostics(
            Some(7980 * MIB),
            &[
                "sample_stale".to_owned(),
                format!("total_bytes={}", 11671 * MIB),
                "protected=2048 MiB".to_owned(),
                "pressure=closed".to_owned(),
                "sample_ms=184".to_owned(),
                "sample_age=9 ms".to_owned(),
            ],
        );
        assert_eq!(metrics.available, Some(7980 * MIB));
        assert_eq!(metrics.total_bytes, Some(11671 * MIB));
        assert_eq!(metrics.protected_mib, Some(2048));
        assert_eq!(metrics.pressure_closed, Some(true));
        assert_eq!(metrics.sample_age, Some(9));
        let open = Metrics::from_diagnostics(
            None,
            &["pressure=open".to_owned(), "protected=512 MiB".to_owned()],
        );
        assert_eq!(open.pressure_closed, Some(false));
        assert_eq!(open.protected_mib, Some(512));
        assert_eq!(open.total_bytes, None);

        let mut fixture = rich_fixture();
        fixture.diagnostics.push("pressure=open".to_owned());
        let mut app = App::default();
        for _ in 0..(HISTORY_LIMIT + 5) {
            run_refresh(&mut app, &mut fixture).expect("bounded refresh");
        }
        assert_eq!(app.history.len(), HISTORY_LIMIT);
        assert!(app.history.iter().all(
            |point| point.available == Some(8394 * MIB) && point.pressure_closed == Some(false)
        ));

        fixture.available = None;
        fixture.diagnostics.clear();
        run_refresh(&mut app, &mut fixture).expect("missing sample refresh");
        assert_eq!(app.history.len(), HISTORY_LIMIT);
        assert_eq!(app.metrics.available, None);
        assert_eq!(app.metrics.pressure_closed, None);
    }

    #[test]
    fn help_shortcuts_no_color_and_navigation_work() {
        assert!(color_enabled(None));
        assert!(color_enabled(Some(OsStr::new(""))));
        assert!(!color_enabled(Some(OsStr::new("1"))));
        let plain = Theme::plain();
        assert_eq!(plain.cyan(), Style::default());
        assert_eq!(plain.mint(), Style::default());
        assert_eq!(plain.amber(), Style::default());
        assert_eq!(
            plain.selected(),
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        );
        assert_eq!(plain.border(), Style::default());
        assert_eq!(plain.selected().bg, None);
        assert_eq!(CYAN, Color::Rgb(100, 206, 231));
        assert_eq!(MINT, Color::Rgb(105, 223, 179));
        assert_eq!(AMBER, Color::Rgb(244, 188, 107));
        assert_eq!(SLATE, Color::Rgb(92, 118, 148));
        assert_eq!(PETROL, Color::Rgb(16, 54, 72));
        let color = Theme::default();
        assert_eq!(color.cyan().fg, Some(CYAN));
        assert_eq!(color.mint().fg, Some(MINT));
        assert_eq!(color.amber().fg, Some(AMBER));
        assert_eq!(color.border().fg, Some(SLATE));
        assert_eq!(color.selected().bg, Some(PETROL));
        assert_eq!(color.selected().fg, Some(INK));

        let mut fixture = rich_fixture();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("refresh");
        let outcome = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        );
        assert_eq!(outcome, KeyOutcome::Unchanged);
        assert_eq!(app.overlay, Overlay::Help);
        let help = render_text(&mut app, 80, 24);
        assert!(help.contains("NAVIGATION"));
        assert!(help.contains("STATUS LEGEND"));
        assert!(help.contains("full host, raw doctor"));
        assert!(help.contains("? or h  toggle help"));
        assert!(!help.contains("READ-ONLY & PRIVACY"));
        for _ in 0..20 {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            );
            let _ = render_text(&mut app, 80, 24);
        }
        assert!(app.help_scroll > 0);
        let bottom = render_text(&mut app, 80, 24);
        assert!(bottom.contains("READ-ONLY & PRIVACY"));
        assert!(bottom.contains("NO_COLOR"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::None);

        assert_eq!(
            handle_key(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
            KeyOutcome::SelectionChanged
        );
        assert_eq!(app.selected, Some(3));
        run_refresh_why(&mut app, &mut fixture).expect("why end");
        assert_eq!(
            handle_key(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            KeyOutcome::SelectionChanged
        );
        assert_eq!(app.selected, Some(0));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
        );
        assert_eq!(app.selected, Some(1));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
        );
        assert_eq!(app.selected, Some(0));
        // `g` opens Groups and never moves the selection; `G` is unbound.
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            ),
            KeyOutcome::OpenGroups
        );
        assert_eq!(app.selected, Some(0));
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE),
            ),
            KeyOutcome::Unchanged
        );
        assert_eq!(app.selected, Some(0));

        let plain_app_text = render_text(&mut app, 120, 36);
        assert!(plain_app_text.contains("Puffkip"));
        assert!(plain_app_text.contains('▁') || plain_app_text.contains('█'));
    }

    #[test]
    fn integrations_overview_loads_on_keypress_only_and_is_path_free() {
        fn no_load() -> io::Result<Vec<String>> {
            panic!("coverage must load only when opening the overview");
        }

        let temp = tempfile::tempdir().expect("synthetic temporary directory");
        let coverage_path = temp.path().join("coverage.txt");
        let mut lines = vec![
            "Shell adapters: installed".to_owned(),
            "MCP server: configured".to_owned(),
            "Agent skill: missing".to_owned(),
            "User service: not installed".to_owned(),
        ];
        for index in 0..18 {
            lines.push(format!("Adapter {index:02}: status line {index:02}"));
        }
        std::fs::write(&coverage_path, lines.join("\n")).expect("synthetic coverage fixture");
        let hidden_path = temp.path().to_string_lossy().into_owned();

        let mut fixture = rich_fixture();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
        let requests_before = fixture.requests.clone();
        let mut loads = 0usize;
        let outcome = handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            || {
                loads += 1;
                let text = std::fs::read_to_string(&coverage_path)?;
                Ok(text.lines().map(str::to_owned).collect())
            },
        );
        assert_eq!(outcome, KeyOutcome::Unchanged);
        assert_eq!(loads, 1);
        assert_eq!(app.overlay, Overlay::Integrations);
        assert_eq!(fixture.requests, requests_before);
        assert_eq!(fixture.mutations, 0);

        let text = render_text(&mut app, 100, 28);
        assert!(text.contains("Integrations"));
        assert!(text.contains("read-only coverage"));
        assert!(text.contains("COVERAGE"));
        assert!(text.contains("Shell adapters: installed"));
        assert!(text.contains("MCP server: configured"));
        assert!(text.contains("Agent skill: missing"));
        assert!(text.contains("i close overview"));
        assert!(!text.contains("coverage.txt"));
        assert!(!text.contains(&hidden_path));

        for _ in 0..12 {
            assert_eq!(
                handle_key_with_coverage(
                    &mut app,
                    KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                    no_load,
                ),
                KeyOutcome::Unchanged
            );
            let _ = render_text(&mut app, 100, 28);
        }
        assert!(app.integrations_scroll > 0);
        let scrolled = render_text(&mut app, 100, 28);
        assert!(scrolled.contains("Adapter 17: status line 17"));
        let scrolled_to = app.integrations_scroll;
        handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            no_load,
        );
        assert!(app.integrations_scroll < scrolled_to);
        assert_eq!(
            handle_key_with_coverage(
                &mut app,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                no_load,
            ),
            KeyOutcome::SelectionChanged
        );
        assert_eq!(app.selected, Some(1));
        assert_eq!(fixture.mutations, 0);

        let outcome = handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::Char('I'), KeyModifiers::NONE),
            no_load,
        );
        assert_eq!(outcome, KeyOutcome::Unchanged);
        assert_eq!(app.overlay, Overlay::None);
        let main = render_text(&mut app, 100, 28);
        assert!(!main.contains("COVERAGE"));
        assert!(main.contains("Selected job"));
    }

    #[test]
    fn integrations_overview_demo_error_and_empty_status_are_safe() {
        fn live_forbidden() -> io::Result<Vec<String>> {
            panic!("demo must not read live integrations");
        }

        let mut demo_app = App::new(Theme::plain());
        demo_app.demo = true;
        let mut source = DemoSource::new();
        source
            .load(DEMO_SNAPSHOT_SCENE, &mut demo_app)
            .expect("demo state");
        handle_key_with_coverage(
            &mut demo_app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            live_forbidden,
        );
        assert_eq!(demo_app.overlay, Overlay::Integrations);
        let demo_text = render_text(&mut demo_app, 100, 28);
        assert!(demo_text.contains("DEMO · synthetic integration status"));
        assert!(demo_text.contains("no live configuration was read"));
        assert!(demo_text.contains("Shell adapters · installed (synthetic)"));
        assert!(!demo_text.contains(DEMO_HOST));

        let temp = tempfile::tempdir().expect("synthetic temporary directory");
        let temp_path = temp.path().to_string_lossy().into_owned();
        let hidden = temp
            .path()
            .join("missing-coverage")
            .to_string_lossy()
            .into_owned();
        let mut app = App::default();
        handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            || {
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("unable to read {hidden}"),
                ))
            },
        );
        assert_eq!(app.overlay, Overlay::Integrations);
        assert!(app.integrations_error);
        let error_text = render_text(&mut app, 100, 28);
        assert!(error_text.contains("Integration status is unavailable right now."));
        assert!(!error_text.contains("missing-coverage"));
        assert!(!error_text.contains("unable to read"));
        assert!(!error_text.contains(&temp_path));

        handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            || -> io::Result<Vec<String>> { panic!("closing must not reload") },
        );
        assert_eq!(app.overlay, Overlay::None);
        handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            || -> io::Result<Vec<String>> { Ok(Vec::new()) },
        );
        let empty_text = render_text(&mut app, 100, 28);
        assert!(empty_text.contains("No integration status reported."));
        assert!(!app.integrations_error);
    }

    #[test]
    fn integrations_shortcut_appears_in_help_footer_and_navigation() {
        let mut fixture = rich_fixture();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
        let main = render_text(&mut app, 120, 30);
        assert!(main.contains("i integrations"));
        assert!(main.contains("d diagnostics"));
        assert!(main.contains("? help"));
        assert!(main.contains("s Settings"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        );
        let help = render_text(&mut app, 120, 36);
        assert!(help.contains("NAVIGATION"));
        assert!(help.contains("integrations overview"));
        assert!(help.contains("nothing is installed or changed"));
        assert!(help.contains("? or h  toggle help"));
        for _ in 0..10 {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            );
            let _ = render_text(&mut app, 120, 36);
        }
        let bottom = render_text(&mut app, 120, 36);
        assert!(bottom.contains("READ-ONLY & PRIVACY"));
        assert!(bottom.contains("only when i is pressed"));
    }

    #[test]
    fn diagnostic_view_parses_versions_swap_agents_and_external_fields() {
        let view = DiagnosticView::parse(&[
            format!("daemon_version={}", crate::brand::VERSION),
            format!("swap_total_bytes={}", 4 * GIB),
            "swap_free_bytes=unknown".to_owned(),
            "swapout_bytes_per_sec=8192".to_owned(),
            "external_builds=2".to_owned(),
            "process_scan=partial".to_owned(),
            "agent=claude path=covered herdr=yes".to_owned(),
            "agent=codex path=unknown".to_owned(),
            format!("external=tsc rss_bytes={} agent=claude", 312 * MIB),
            "external=vitest rss_bytes=unknown".to_owned(),
            "unrelated_field=ignored".to_owned(),
        ]);
        assert_eq!(view.daemon_version.as_deref(), Some(crate::brand::VERSION));
        assert!(!view.version_mismatch());
        assert_eq!(view.swap_total_bytes, Some(4 * GIB));
        assert_eq!(view.swap_free_bytes, None);
        assert_eq!(view.swapout_bytes_per_sec, Some(8192));
        assert_eq!(view.external_builds, Some(2));
        assert_eq!(view.process_scan, ProcessScan::Partial);
        assert_eq!(
            view.agents,
            vec![
                AgentInfo {
                    orca: false,
                    name: "claude".to_owned(),
                    path: "covered".to_owned(),
                    herdr: "yes".to_owned(),
                    session: None,
                },
                AgentInfo {
                    orca: false,
                    name: "codex".to_owned(),
                    path: "unknown".to_owned(),
                    herdr: "unknown".to_owned(),
                    session: None,
                },
            ]
        );
        assert_eq!(
            view.externals,
            vec![
                ExternalBuildInfo {
                    name: "tsc".to_owned(),
                    rss_bytes: Some(312 * MIB),
                    agent: "claude".to_owned(),
                },
                ExternalBuildInfo {
                    name: "vitest".to_owned(),
                    rss_bytes: None,
                    agent: "unknown".to_owned(),
                },
            ]
        );
        assert!(view.has_external_builds());
        assert_eq!(view.warning_external_count(), Some(2));
        assert_eq!(view.external_count_label(), "2");

        let missing = DiagnosticView::parse(&[
            "external_builds=unknown".to_owned(),
            "process_scan=bogus".to_owned(),
        ]);
        assert_eq!(missing.daemon_version_label(), "unknown");
        assert_eq!(missing.external_builds, None);
        assert_eq!(missing.external_count_label(), "unknown");
        assert!(!missing.has_external_builds());
        assert_eq!(missing.warning_external_count(), None);
        assert_eq!(missing.process_scan, ProcessScan::Unknown);

        let mismatch = DiagnosticView::parse(&["daemon_version=0.5.0".to_owned()]);
        assert!(mismatch.version_mismatch());

        let listed = DiagnosticView::parse(&[
            "external_builds=unknown".to_owned(),
            "external=tsc rss_bytes=123 agent=claude".to_owned(),
        ]);
        assert_eq!(listed.warning_external_count(), Some(1));
        assert!(listed.has_external_builds());
    }

    #[test]
    fn main_and_diagnostics_show_versions_swap_pressure_and_warnings() {
        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.diagnostics = vec![
            format!("daemon_version={}", crate::brand::VERSION),
            format!("swap_total_bytes={}", 4 * GIB),
            format!("swap_free_bytes={}", 3 * GIB),
            "swapout_bytes_per_sec=8192".to_owned(),
            "external_builds=1".to_owned(),
            "process_scan=complete".to_owned(),
            "agent=claude path=covered herdr=yes".to_owned(),
            format!("external=tsc rss_bytes={} agent=claude", 312 * MIB),
            format!("total_bytes={}", 11671 * MIB),
            "protected=2048 MiB".to_owned(),
            "pressure=open".to_owned(),
            "sample_age=9 ms".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
        let main = render_text(&mut app, 80, 24);
        assert!(main.contains(&format!("Puffkip {}", crate::brand::VERSION)));
        assert!(main.contains(&format!("daemon {}", crate::brand::VERSION)));
        assert!(main.contains("external build detected"));
        assert!(main.contains("press e for details"));
        assert!(!main.contains("AGENT PATH COVERAGE"));
        assert!(!main.contains("tsc"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 110, 30);
        assert!(diagnostics.contains(&format!("CLI version: {}", crate::brand::VERSION)));
        assert!(diagnostics.contains(&format!("Daemon version: {}", crate::brand::VERSION)));
        assert!(diagnostics.contains("Process scan: complete"));
        assert!(diagnostics.contains("External builds: 1"));
        assert!(diagnostics.contains("Swap total: 4.00 GiB"));
        assert!(diagnostics.contains("Swap free: 3.00 GiB"));
        assert!(diagnostics.contains("Swap out: 8 KiB/s"));
        assert!(diagnostics.contains("Pressure: open"));
        assert!(diagnostics.contains("external builds detected"));
        assert!(diagnostics.contains(&format!("- daemon_version={}", crate::brand::VERSION)));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        fixture.diagnostics = vec![
            "external_builds=0".to_owned(),
            "process_scan=complete".to_owned(),
        ];
        run_refresh(&mut app, &mut fixture).expect("refresh without version");
        let main = render_text(&mut app, 80, 24);
        assert!(main.contains("daemon unknown"));
        assert!(!main.contains("external build detected"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 110, 30);
        assert!(diagnostics.contains("Daemon version: unknown"));
        assert!(diagnostics.contains("External builds: 0"));
        assert!(diagnostics.contains("Swap total: unknown"));
        assert!(diagnostics.contains("Swap free: unknown"));
        assert!(diagnostics.contains("Swap out: unknown"));
        assert!(!diagnostics.contains("external builds detected"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );

        fixture.diagnostics = vec![
            "daemon_version=0.5.0".to_owned(),
            "external_builds=unknown".to_owned(),
            "process_scan=unknown".to_owned(),
        ];
        run_refresh(&mut app, &mut fixture).expect("refresh with mismatch");
        let main = render_text(&mut app, 80, 24);
        assert!(main.contains("daemon 0.5.0"));
        assert!(main.contains(&format!("differs from CLI {}", crate::brand::VERSION)));
        assert!(!main.contains("external build detected"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 120, 36);
        assert!(diagnostics.contains(&format!(
            "Daemon version: 0.5.0 (differs from CLI {})",
            crate::brand::VERSION
        )));
        assert!(diagnostics.contains("Process scan: unknown"));
        assert!(diagnostics.contains("External builds: unknown"));
    }

    #[test]
    fn agents_overlay_is_scrollable_read_only_and_shows_path_and_rss() {
        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        let mut diagnostics = vec![
            format!("daemon_version={}", crate::brand::VERSION),
            "process_scan=partial".to_owned(),
            "external_builds=2".to_owned(),
            format!("swap_total_bytes={}", 4 * GIB),
            format!("swap_free_bytes={}", 3 * GIB),
            "swapout_bytes_per_sec=4096".to_owned(),
        ];
        for index in 0..18 {
            diagnostics.push(format!("agent=agent{index:02} path=covered herdr=yes"));
        }
        diagnostics.push(format!("external=tsc rss_bytes={} agent=claude", 312 * MIB));
        diagnostics.push("external=vitest rss_bytes=unknown agent=unknown".to_owned());
        fixture.diagnostics = diagnostics;
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
        let requests_before = fixture.requests.clone();
        let main = render_text(&mut app, 80, 24);
        assert!(!main.contains("AGENT PATH COVERAGE"));
        assert!(!main.contains("agent17"));

        assert_eq!(
            handle_key_with_coverage(
                &mut app,
                KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
                || -> io::Result<Vec<String>> { panic!("e must not load coverage") },
            ),
            KeyOutcome::Refresh
        );
        assert_eq!(app.overlay, Overlay::Agents);
        // The key only asks the loop for a fresh scan; it sends nothing.
        assert_eq!(app.scan_at, None);
        assert_eq!(fixture.requests, requests_before);
        assert_eq!(fixture.mutations, 0);

        let top = render_text(&mut app, 100, 28);
        assert!(top.contains("Agents & external builds"));
        assert!(top.contains("PROCESS & VERSIONS"));
        assert!(top.contains("Process scan: partial"));
        assert!(top.contains("External builds: 2"));
        let note = render_text(&mut app, 140, 28);
        assert!(note.contains("Live local process scan while open"));
        assert!(!note.contains("no extra query or scan"));
        assert!(top.contains("Swap total: 4.00 GiB"));
        assert!(top.contains("free: 3.00 GiB"));
        assert!(top.contains("swapout: 4 KiB/s"));
        assert!(top.contains("EXTERNAL BUILDS"));
        assert!(top.contains("RSS 312 MiB"));
        assert!(top.contains("agent claude"));
        assert!(top.contains("vitest"));
        assert!(top.contains("RSS unknown"));
        assert!(top.contains("agent unknown"));
        assert!(top.contains("AGENT PATH COVERAGE"));
        assert!(top.contains("PATH covered"));
        assert!(top.contains("herdr yes"));
        assert!(top.contains("agent00"));
        assert!(!top.contains("agent17"));

        for _ in 0..20 {
            assert_eq!(
                handle_key_with_coverage(
                    &mut app,
                    KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                    || -> io::Result<Vec<String>> { panic!("scrolling must not load coverage") },
                ),
                KeyOutcome::Unchanged
            );
            let _ = render_text(&mut app, 100, 28);
        }
        assert!(app.agents_scroll > 0);
        let bottom = render_text(&mut app, 100, 28);
        assert!(bottom.contains("agent17"));
        let scrolled_to = app.agents_scroll;
        handle_key_with_coverage(
            &mut app,
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            || -> io::Result<Vec<String>> { panic!("scrolling must not load coverage") },
        );
        assert!(app.agents_scroll < scrolled_to);

        assert_eq!(
            handle_key_with_coverage(
                &mut app,
                KeyEvent::new(KeyCode::Char('E'), KeyModifiers::NONE),
                || -> io::Result<Vec<String>> { panic!("closing must not load coverage") },
            ),
            KeyOutcome::Unchanged
        );
        assert_eq!(app.overlay, Overlay::None);
        let main = render_text(&mut app, 80, 24);
        assert!(!main.contains("AGENT PATH COVERAGE"));
        assert!(main.contains("Selected job"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::Agents);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::Help);
        assert_eq!(fixture.mutations, 0);
    }

    #[test]
    fn formatting_helpers_help_and_demo_expose_synthetic_system_details() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1 KiB");
        assert_eq!(format_bytes(312 * MIB), "312 MiB");
        assert_eq!(format_bytes(4 * GIB), "4.00 GiB");
        assert_eq!(format_rate(8192), "8 KiB/s");
        assert_eq!(format_optional_bytes(None), "unknown");
        assert_eq!(format_optional_rate(None), "unknown");
        let text = snapshot(120, 36).expect("synthetic snapshot");
        assert!(text.contains(&format!("Puffkip {}", crate::brand::VERSION)));
        assert!(text.contains(&format!("daemon {}", crate::brand::VERSION)));
        assert!(text.contains("external builds detected"));
        assert!(text.contains("press e for details"));
        let compact = snapshot(80, 24).expect("compact synthetic snapshot");
        assert!(compact.contains(&format!("Puffkip {}", crate::brand::VERSION)));
        assert!(compact.contains("external builds detected"));

        let frame = demo_frame(DEMO_SNAPSHOT_SCENE);
        let view = DiagnosticView::parse(&frame.diagnostics);
        assert_eq!(view.daemon_version.as_deref(), Some(crate::brand::VERSION));
        assert_eq!(view.external_builds, Some(2));
        assert_eq!(view.process_scan, ProcessScan::Partial);
        assert_eq!(view.agents.len(), 3);
        assert_eq!(view.externals.len(), 2);
        assert!(view.swap_total_bytes.is_some());
        assert!(view.swap_free_bytes.is_some());
        assert_eq!(view.swapout_bytes_per_sec, Some(0));

        let mut app = App::new(Theme::plain());
        app.demo = true;
        let mut source = DemoSource::new();
        source
            .load(DEMO_SNAPSHOT_SCENE, &mut app)
            .expect("demo state");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        );
        assert_eq!(app.overlay, Overlay::Agents);
        let agents = render_text(&mut app, 100, 28);
        assert!(agents.contains("DEMO · synthetic agents and external builds"));
        assert!(agents.contains("not live process data"));
        assert!(agents.contains("Process scan: partial"));
        assert!(agents.contains("PATH covered"));
        assert!(agents.contains("herdr yes"));
        assert!(agents.contains("tsc"));
        assert!(agents.contains("RSS 312 MiB"));
        assert!(agents.contains("vitest"));
        assert!(agents.contains("RSS 256 MiB"));
        assert!(!agents.contains(DEMO_HOST));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        );
        let help_top = render_text(&mut app, 100, 36);
        assert!(help_top.contains("agents & external builds"));
        for _ in 0..20 {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            );
            let _ = render_text(&mut app, 100, 36);
        }
        let help_bottom = render_text(&mut app, 100, 36);
        assert!(help_bottom.contains("daemon_version"));
        assert!(help_bottom.contains("reads unknown"));
        assert!(help_bottom.contains("external builds are detected"));
    }

    #[test]
    fn swap_is_visible_on_main_and_agents_for_demo_and_live_at_target_sizes() {
        for (width, height) in [(80, 24), (100, 28)] {
            for scene in [0, DEMO_SNAPSHOT_SCENE] {
                let mut app = App::new(Theme::plain());
                app.demo = true;
                let mut source = DemoSource::new();
                source.load(scene, &mut app).expect("demo state");
                let main = render_text(&mut app, width, height);
                assert!(
                    main.contains("Swap total:"),
                    "demo main swap at {width}x{height}: {main}"
                );
                assert!(main.contains("free:"), "demo main free at {width}x{height}");
                assert!(
                    main.contains("swapout:"),
                    "demo main swapout at {width}x{height}"
                );
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
                );
                let agents = render_text(&mut app, width, height);
                assert!(
                    agents.contains("Swap total:"),
                    "demo agents swap at {width}x{height}: {agents}"
                );
                assert!(
                    agents.contains("free:"),
                    "demo agents free at {width}x{height}"
                );
                assert!(
                    agents.contains("swapout:"),
                    "demo agents swapout at {width}x{height}"
                );
                assert!(agents.contains("EXTERNAL BUILDS"));
            }

            let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
            fixture.diagnostics = vec![
                format!("daemon_version={}", crate::brand::VERSION),
                format!("swap_total_bytes={}", 4 * GIB),
                format!("swap_free_bytes={}", 3 * GIB),
                "swapout_bytes_per_sec=8192".to_owned(),
                "external_builds=1".to_owned(),
                "process_scan=complete".to_owned(),
                "agent=claude path=covered herdr=yes".to_owned(),
                format!("external=tsc rss_bytes={} agent=claude", 312 * MIB),
            ];
            let mut app = App::default();
            run_refresh(&mut app, &mut fixture).expect("synthetic refresh");
            let main = render_text(&mut app, width, height);
            assert!(
                main.contains("Swap total: 4.00 GiB"),
                "live main total at {width}x{height}: {main}"
            );
            assert!(
                main.contains("free: 3.00 GiB"),
                "live main free at {width}x{height}"
            );
            assert!(
                main.contains("swapout: 8 KiB/s"),
                "live main swapout at {width}x{height}"
            );
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
            );
            let agents = render_text(&mut app, width, height);
            assert!(
                agents.contains("Swap total: 4.00 GiB"),
                "live agents total at {width}x{height}: {agents}"
            );
            assert!(
                agents.contains("free: 3.00 GiB"),
                "live agents free at {width}x{height}"
            );
            assert!(
                agents.contains("swapout: 8 KiB/s"),
                "live agents swapout at {width}x{height}"
            );
            assert!(agents.contains("EXTERNAL BUILDS"));
            assert!(agents.contains("RSS 312 MiB"));
        }
    }

    #[test]
    fn host_cpu_load_and_psi_parse_render_and_keep_unknowns() {
        let metrics = Metrics::from_diagnostics(
            None,
            &[
                "cpu_bp=12550".to_owned(),
                "load1=156".to_owned(),
                "load5=112".to_owned(),
                "load15=98".to_owned(),
                "psi_cpu_bp=234".to_owned(),
                "psi_memory_bp=0".to_owned(),
                "psi_io_bp=unknown".to_owned(),
            ],
        );
        assert_eq!(metrics.cpu_bp, Some(12550));
        assert_eq!(metrics.load1, Some(156));
        assert_eq!(metrics.load5, Some(112));
        assert_eq!(metrics.load15, Some(98));
        assert_eq!(metrics.psi_cpu_bp, Some(234));
        assert_eq!(metrics.psi_memory_bp, Some(0));
        assert_eq!(metrics.psi_io_bp, None);
        assert_eq!(format_bp_percent(10_000), "100.00%");
        assert_eq!(format_bp_percent(12550), "125.50%");
        assert_eq!(format_bp_percent(0), "0.00%");
        assert_eq!(format_centi(156), "1.56");
        assert_eq!(format_optional_bp(None), "unknown");
        assert_eq!(format_optional_centi(None), "unknown");
        assert_eq!(cpu_sparkline_string(&[0, 5000, 10_000]), "▁▄█");

        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.available = None;
        fixture.diagnostics = vec![
            "cpu_bp=12550".to_owned(),
            "load1=156".to_owned(),
            "load5=112".to_owned(),
            "load15=98".to_owned(),
            "psi_cpu_bp=234".to_owned(),
            "psi_memory_bp=0".to_owned(),
            "psi_io_bp=unknown".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("host vitals refresh");
        assert_eq!(app.history.len(), 1);
        assert_eq!(app.history[0].cpu_bp, Some(12550));
        let compact = render_text(&mut app, 80, 24);
        assert!(compact.contains("CPU"));
        assert!(compact.contains("load 1/5/15"));
        assert!(compact.contains("1.56"));
        assert!(compact.contains("1.12"));
        assert!(compact.contains("0.98"));
        assert!(compact.contains("125.50%"));
        assert!(compact.contains("PSI"));
        assert!(compact.contains("cpu 2.34%"));
        assert!(compact.contains("mem 0.00%"));
        assert!(compact.contains("io unknown"));
        assert!(!compact.contains("12550"));

        let wide = render_text(&mut app, 120, 36);
        assert!(wide.contains("CPU"));
        assert!(wide.contains("load 1/5/15 1.56 1.12 0.98"));
        assert!(wide.contains("1 sample"));
        assert!(wide.contains("cpu 2.34% · mem 0.00% · io unknown"));
    }

    #[test]
    fn native_macos_pressure_parses_and_keeps_linux_psi_separate() {
        let metrics = Metrics::from_diagnostics(
            None,
            &[
                "notification_level=warning".to_owned(),
                "sysctl_pressure_level=normal".to_owned(),
                "psi_cpu_bp=234".to_owned(),
            ],
        );
        let native = metrics.native_pressure.expect("native pressure");
        assert_eq!(
            native.notification_level,
            Some(NativePressureLevel::Warning)
        );
        assert_eq!(native.sysctl_level, Some(NativePressureLevel::Normal));
        assert_eq!(native.notification_label(), "warning");
        assert_eq!(native.sysctl_label(), "normal");
        assert_eq!(metrics.psi_cpu_bp, Some(234));

        let partial = Metrics::from_diagnostics(None, &["notification_level=bogus".to_owned()]);
        let native = partial.native_pressure.expect("partial pressure");
        assert_eq!(
            native.notification_level,
            Some(NativePressureLevel::Unknown)
        );
        assert_eq!(native.sysctl_label(), "unknown");
        assert_eq!(NativePressureLevel::Unavailable.label(), "unavailable");
        assert_eq!(NativePressureLevel::Critical.label(), "critical");

        let linux = Metrics::from_diagnostics(
            None,
            &[
                "psi_cpu_bp=234".to_owned(),
                "psi_memory_bp=0".to_owned(),
                "psi_io_bp=unknown".to_owned(),
                "pressure_thresholds=psi_close=1.00%,psi_recover=0.50%".to_owned(),
            ],
        );
        assert!(linux.native_pressure.is_none());
        assert_eq!(linux.psi_cpu_bp, Some(234));
    }

    #[test]
    fn macos_vitals_and_diagnostics_show_native_pressure_and_swap() {
        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.available = Some(8 * GIB);
        fixture.diagnostics = vec![
            format!("total_bytes={}", 16 * GIB),
            "protected=2048 MiB".to_owned(),
            "pressure=open".to_owned(),
            "sample_age=12 ms".to_owned(),
            "notification_level=warning".to_owned(),
            "sysctl_pressure_level=normal".to_owned(),
            "recovery_state=open".to_owned(),
            format!("swap_total_bytes={}", 4 * GIB),
            format!("swap_free_bytes={}", 3 * GIB),
            "swapout_bytes_per_sec=8192".to_owned(),
            "cpu_bp=12550".to_owned(),
            "load1=156".to_owned(),
            "load5=112".to_owned(),
            "load15=98".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("mac synthetic refresh");

        let compact = render_text(&mut app, 80, 24);
        assert!(compact.contains("macOS"));
        assert!(compact.contains("warning/normal · swap 3.00/4.00 GiB · 8 KiB/s"));
        assert!(!compact.contains("PSI"));

        let medium = render_text(&mut app, 100, 28);
        assert!(medium.contains("notify warning · sysctl normal"));
        assert!(medium.contains("swap free 3.00/4.00 GiB · 8 KiB/s"));
        assert!(!medium.contains("PSI"));

        let wide = render_text(&mut app, 120, 36);
        assert!(wide.contains("memory, CPU, load & pressure"));
        assert!(
            wide.contains("notify warning · sysctl normal · swap free 3.00/4.00 GiB · out 8 KiB/s")
        );
        assert!(!wide.contains("PSI"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 120, 36);
        assert!(diagnostics.contains("macOS pressure: notify warning · sysctl normal"));
        assert!(diagnostics.contains("Swap total: 4.00 GiB"));
        assert!(diagnostics.contains("Swap free: 3.00 GiB"));
        assert!(diagnostics.contains("Swap out: 8 KiB/s"));
        assert!(!diagnostics.contains("PSI CPU/memory/IO"));
    }

    #[test]
    fn macos_native_pressure_keeps_unknown_values_honest() {
        let mut fixture = Fixture::new(vec![]);
        fixture.available = None;
        fixture.diagnostics = vec![
            "notification_level=unavailable".to_owned(),
            "sysctl_pressure_level=unknown".to_owned(),
            "swap_total_bytes=unknown".to_owned(),
            "swap_free_bytes=unknown".to_owned(),
            "swapout_bytes_per_sec=unknown".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("mac unknown refresh");

        let compact = render_text(&mut app, 80, 24);
        assert!(compact.contains("macOS"));
        assert!(compact.contains("unavailable/unknown · swap free unknown"));
        assert!(!compact.contains("PSI"));
        assert!(!compact.contains("0 B/s"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 120, 36);
        assert!(diagnostics.contains("macOS pressure: notify unavailable · sysctl unknown"));
        assert!(diagnostics.contains("Swap total: unknown"));
        assert!(diagnostics.contains("Swap free: unknown"));
        assert!(diagnostics.contains("Swap out: unknown"));
        assert!(!diagnostics.contains("PSI CPU/memory/IO"));
    }

    #[test]
    fn cpu_history_is_bounded_and_never_invents_missing_samples() {
        let mut fixture = Fixture::new(vec![]);
        fixture.available = None;
        let mut app = App::default();
        for value in 100..(100 + HISTORY_LIMIT as u64 + 5) {
            fixture.diagnostics = vec![format!("cpu_bp={value}")];
            run_refresh(&mut app, &mut fixture).expect("cpu refresh");
        }
        assert_eq!(app.history.len(), HISTORY_LIMIT);
        let expected_first = 100 + 5;
        assert_eq!(app.history[0].cpu_bp, Some(expected_first));
        assert_eq!(
            app.history[HISTORY_LIMIT - 1].cpu_bp,
            Some(100 + HISTORY_LIMIT as u64 + 4)
        );
        assert_eq!(app.metrics.psi_cpu_bp, None);

        fixture.diagnostics = vec!["cpu_bp=unknown".to_owned()];
        run_refresh(&mut app, &mut fixture).expect("unknown cpu refresh");
        assert_eq!(app.history.len(), HISTORY_LIMIT);
        assert_eq!(app.metrics.cpu_bp, None);
        let text = render_text(&mut app, 80, 24);
        assert!(text.contains("load unknown unknown unknown"));
    }

    #[test]
    fn job_usage_is_parsed_and_rendered_tree_then_root() {
        let view = DiagnosticView::parse(&[
            "usage_ticket=1 cpu_bp=12550 rss_bytes=314572800 root_cpu_bp=5000 root_rss_bytes=unknown"
                .to_owned(),
            "usage_ticket=unknown cpu_bp=1".to_owned(),
        ]);
        assert_eq!(view.usages.len(), 1);
        assert_eq!(
            view.usages[0],
            JobUsage {
                ticket: 1,
                cpu_bp: Some(12550),
                rss_bytes: Some(300 * MIB),
                root_cpu_bp: Some(5000),
                root_rss_bytes: None,
            }
        );

        let mut fixture = Fixture::new(vec![
            job("build", 1, 6144, Phase::Running),
            job("check", 2, 5120, Phase::Uncertain),
        ]);
        fixture.diagnostics = vec![
            "usage_ticket=1 cpu_bp=12550 rss_bytes=314572800 root_cpu_bp=5000 root_rss_bytes=unknown".to_owned(),
            "usage_ticket=2 cpu_bp=unknown rss_bytes=123 root_cpu_bp=unknown root_rss_bytes=100".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("usage refresh");
        assert_eq!(app.selected, Some(0));
        let text = render_text(&mut app, 120, 36);
        assert!(text.contains("Usage tree: CPU 125.50% · RSS 300 MiB"));
        assert!(text.contains("Usage root: CPU 50.00% · RSS unknown"));
        let tree = text.find("Usage tree:").expect("tree usage line");
        let root = text.find("Usage root:").expect("root usage line");
        assert!(tree < root);
        assert!(text.contains("Active job usage"));
        assert!(text.contains("check"));
        assert!(text.contains("123 B"));
        assert!(text.contains("100 B"));
        let compact = render_text(&mut app, 80, 24);
        assert!(compact.contains("125.50%"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        let diagnostics = render_text(&mut app, 120, 36);
        assert!(diagnostics.contains("ACTIVE JOB USAGE"));
        assert!(diagnostics.contains("- usage_ticket=1 cpu_bp=12550"));
        assert!(diagnostics.contains("root CPU 50.00%"));
    }

    #[test]
    fn selected_detail_shows_rss_utilization_safely_and_clear_wait_reason() {
        assert_eq!(rss_utilization_bp(Some(300 * MIB), 6144 * MIB), Some(488));
        assert_eq!(rss_utilization_bp(None, 6144 * MIB), None);
        assert_eq!(rss_utilization_bp(Some(300 * MIB), 0), None);
        assert_eq!(rss_utilization_bp(Some(2 * MIB), MIB), Some(20_000));
        assert_eq!(rss_utilization_bp(Some(u64::MAX), u64::MAX), Some(10_000));
        assert_eq!(rss_utilization_bp(Some(u64::MAX), 1), Some(u64::MAX));
        let zero = rss_utilization_line(
            Theme::plain(),
            0,
            Some(&JobUsage {
                ticket: 1,
                rss_bytes: Some(300 * MIB),
                ..JobUsage::default()
            }),
        );
        let zero_text: String = zero
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(zero_text.contains("300 / 0 MiB reserved"));
        assert!(zero_text.contains("unknown"));
        assert!(!zero_text.contains("NaN"));

        let mut fixture = Fixture::new(vec![job("check", 2, 6144, Phase::Queued)]).with_decision(
            "check",
            Some(Decision {
                evidence: None,
                outcome: Outcome::Wait,
                reasons: vec![Reason::Pressure, Reason::InsufficientMemory],
                pending_growth: 512 * MIB,
                budget: 2048 * MIB,
            }),
        );
        fixture.diagnostics = vec![
            "usage_ticket=2 cpu_bp=100 rss_bytes=314572800 root_cpu_bp=50 root_rss_bytes=100"
                .to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("utilization refresh");
        let text = render_text(&mut app, 120, 36);
        assert!(text.contains("RSS utilization: 300 / 6144 MiB reserved · 4.88%"));
        assert!(text.contains("Wait reason: memory pressure, insufficient memory"));
        assert!(text.contains("Blockers: memory pressure, insufficient memory"));

        fixture.diagnostics = vec![
            "usage_ticket=2 cpu_bp=100 rss_bytes=unknown root_cpu_bp=50 root_rss_bytes=100"
                .to_owned(),
        ];
        run_refresh(&mut app, &mut fixture).expect("unknown utilization refresh");
        let unknown = render_text(&mut app, 120, 36);
        assert!(unknown.contains("RSS utilization: unknown / 6144 MiB reserved · unknown"));
        assert!(!unknown.to_ascii_lowercase().contains("nan"));

        let mut zero_fixture = Fixture::new(vec![job("zero", 3, 0, Phase::Running)]);
        zero_fixture.diagnostics = vec![
            "usage_ticket=3 cpu_bp=100 rss_bytes=314572800 root_cpu_bp=50 root_rss_bytes=100"
                .to_owned(),
        ];
        let mut zero_app = App::default();
        run_refresh(&mut zero_app, &mut zero_fixture).expect("zero reservation refresh");
        let zero_render = render_text(&mut zero_app, 120, 36);
        assert!(zero_render.contains("RSS utilization: 300 / 0 MiB reserved · unknown"));
    }

    #[test]
    fn agent_path_missing_or_broken_alerts_on_main_and_agents_view() {
        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.diagnostics = vec![
            "agent=claude path=covered herdr=yes".to_owned(),
            "agent=codex path=missing herdr=no".to_owned(),
            "agent=opencode path=broken herdr=no".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("agent alert refresh");
        let main = render_text(&mut app, 80, 24);
        assert!(main.contains("agent PATH"));
        assert!(main.contains("missing: codex"));
        assert!(main.contains("broken: opencode"));
        assert!(!main.contains("AGENT PATH COVERAGE"));

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        );
        let agents = render_text(&mut app, 100, 40);
        assert!(agents.contains("AGENT PATH COVERAGE"));
        assert!(agents.contains("2 agent PATH missing or broken"));
        assert!(agents.contains("PATH covered"));
        assert!(agents.contains("PATH missing"));
        assert!(agents.contains("PATH broken"));
    }

    #[test]
    fn agent_path_warning_deduplicates_by_agent_with_repeat_counts_and_kind() {
        let view = DiagnosticView::parse(&[
            "agent=claude path=missing herdr=yes".to_owned(),
            "agent=claude path=missing herdr=yes".to_owned(),
            "agent=claude path=missing herdr=yes".to_owned(),
            "agent=codex path=missing herdr=no".to_owned(),
            "agent=codex path=broken herdr=no".to_owned(),
            "agent=opencode path=broken herdr=no".to_owned(),
            "agent=opencode path=covered herdr=no".to_owned(),
            "agent=opencode path=broken herdr=no".to_owned(),
        ]);
        let warning = view.path_warning_text().expect("path warning");
        assert!(warning.contains("missing: claude ×3, codex"));
        assert!(warning.contains("broken: codex, opencode ×2"));
        assert!(!warning.contains("claude, claude"));

        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.diagnostics = vec![
            "agent=claude path=missing herdr=yes".to_owned(),
            "agent=claude path=missing herdr=yes".to_owned(),
            "agent=claude path=missing herdr=yes".to_owned(),
            "agent=opencode path=broken herdr=no".to_owned(),
            "agent=opencode path=broken herdr=no".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("repeat warning refresh");
        let main = render_text(&mut app, 120, 24);
        assert!(main.contains("missing: claude ×3"));
        assert!(main.contains("broken: opencode ×2"));
        assert!(!main.contains("claude, claude"));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        );
        let agents = render_text(&mut app, 140, 40);
        assert!(agents.contains("2 agent PATH missing or broken"));
        assert!(agents.contains("missing: claude ×3"));
        assert!(agents.contains("broken: opencode ×2"));
    }

    #[test]
    fn agent_sessions_are_strict_and_overlay_shows_launchers_and_remedies() {
        assert_eq!(
            parse_session_token("S-0123456789ab"),
            Some("S-0123456789ab".to_owned())
        );
        for invalid in [
            "S-0123456789AB",
            "S-0123456789a",
            "S-0123456789abc",
            "s-0123456789ab",
            "S-0123456789ag",
            "raw-session-canary",
            "",
        ] {
            assert_eq!(
                parse_session_token(invalid),
                None,
                "invalid token {invalid}"
            );
        }
        let view = DiagnosticView::parse(&[
            "agent=claude path=covered herdr=yes orca=yes session=S-0123456789ab".to_owned(),
            "agent=codex path=missing herdr=no session=raw-session-canary".to_owned(),
            "agent=opencode path=broken herdr=unknown orca=yes".to_owned(),
        ]);
        assert_eq!(view.agents[0].session.as_deref(), Some("S-0123456789ab"));
        assert!(view.agents[0].orca);
        assert_eq!(view.agents[1].session, None);
        assert_eq!(view.agents[2].session, None);

        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.diagnostics = vec![
            "agent=claude path=covered herdr=yes orca=yes session=S-0123456789ab".to_owned(),
            "agent=codex path=missing herdr=no session=raw-session-canary".to_owned(),
            "agent=opencode path=broken herdr=unknown orca=yes".to_owned(),
        ];
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("agent session refresh");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        );
        let agents = render_text(&mut app, 140, 40);
        assert!(agents.contains("session S-0123456789ab"));
        assert!(agents.contains("session unknown"));
        assert!(!agents.contains("raw-session-canary"));
        assert!(agents.contains("herdr yes"));
        assert!(agents.contains("orca yes"));
        assert!(agents.contains("orca no"));
        assert!(agents.contains("Launcher Herdr/Orca"));
        assert!(agents.contains("Launcher Orca"));
        assert!(agents.contains("Launcher unknown"));
        assert!(agents.contains("verified PATH"));
        assert!(agents.contains("puffkip agent -- codex"));
        assert!(agents.contains("puffkip agent -- opencode"));
        assert!(agents.contains("puffkip launcher opencode"));
        assert!(agents.contains("puffkip herdr check -- codex"));

        // The live coverage summary must not hide the per-process rows.
        app.agent_summary = vec!["Coverage · read-only".to_owned()];
        let with_summary = render_text(&mut app, 140, 40);
        assert!(with_summary.contains("OBSERVED AGENT PROCESSES"));
        assert!(with_summary.contains("session S-0123456789ab"));
        assert!(with_summary.contains("Launcher Herdr/Orca"));
    }

    #[test]
    fn demo_exposes_host_vitals_sparkline_and_active_job_usage() {
        let frames: Vec<DemoFrame> = (0..DEMO_SCENES).map(demo_frame).collect();
        assert!(
            frames
                .iter()
                .all(|frame| frame.history.iter().all(|point| point.cpu_bp.is_some()))
        );
        let wide = snapshot(120, 36).expect("wide demo snapshot");
        assert!(wide.contains("CPU"));
        assert!(wide.contains("load 1/5/15 1.30 1.02 0.82"));
        assert!(wide.contains("PSI"));
        assert!(wide.contains("cpu 1.06% · mem 2.85% · io 0.64%"));
        assert!(wide.contains("Active job usage"));
        assert!(wide.contains("118.50%"));
        assert!(wide.contains("12.50%"));
        let compact = snapshot(80, 24).expect("compact demo snapshot");
        assert!(compact.contains("CPU"));
        assert!(compact.contains("load 1/5/15"));
        assert!(compact.contains("PSI"));
        assert!(compact.contains("cpu 1.06%"));
        assert!(compact.contains("mem 2.85%"));
        assert!(compact.contains("io 0.64%"));

        let mut app = App::new(Theme::plain());
        app.demo = true;
        let mut source = DemoSource::new();
        source
            .load(DEMO_SNAPSHOT_SCENE, &mut app)
            .expect("demo load");
        assert_eq!(app.metrics.cpu_bp, Some(7480));
        assert_eq!(app.metrics.load1, Some(130));
        assert_eq!(app.metrics.psi_memory_bp, Some(285));
    }

    fn press(app: &mut App, code: KeyCode) -> KeyOutcome {
        handle_key_with_coverage(app, KeyEvent::new(code, KeyModifiers::NONE), || {
            Ok(vec!["Shell adapters: installed".to_owned()])
        })
    }

    #[test]
    fn doctor_and_process_scan_follow_a_slow_cadence_outside_scan_panels() {
        let mut fixture = rich_fixture();
        let mut app = App::default();
        let start = Instant::now();

        // The first refresh always reads Doctor and runs the first scan.
        run_cycle(&mut app, &mut fixture, start).expect("first cycle");
        assert_eq!(fixture.requests, ["status", "doctor", "why"]);
        assert_eq!(fixture.doctor_scans, [true]);
        assert_eq!(app.scan_at, Some(start));
        assert_eq!(app.history.len(), 1);

        // Every status tick refreshes daemon Doctor vitals while the local
        // process scan is reused until the cadence elapses.
        fixture.requests.clear();
        fixture.doctor_scans.clear();
        fixture.jobs.push(job("E44", 4, 256, Phase::Queued));
        fixture.available = Some(1024 * MIB);
        for second in 1..10 {
            run_cycle(&mut app, &mut fixture, start + Duration::from_secs(second))
                .expect("vitals-only cycle");
        }
        assert_eq!(
            fixture.requests.iter().filter(|r| **r == "doctor").count(),
            9
        );
        assert_eq!(
            fixture.requests.iter().filter(|r| **r == "status").count(),
            9
        );
        assert_eq!(fixture.doctor_scans, vec![false; 9]);
        assert_eq!(app.status.as_ref().map(|s| s.jobs.len()), Some(5));
        assert_eq!(app.history.len(), 10);
        assert_eq!(app.metrics.available, Some(1024 * MIB));
        assert_eq!(app.scan_at, Some(start));
        assert!(app.doctor.is_some());

        // The slow cadence elapses and requests a fresh local scan.
        fixture.requests.clear();
        fixture.doctor_scans.clear();
        let due = start + DOCTOR_INTERVAL;
        run_cycle(&mut app, &mut fixture, due).expect("doctor cycle");
        assert_eq!(fixture.requests, ["status", "doctor", "why"]);
        assert_eq!(fixture.doctor_scans, [true]);
        assert_eq!(app.metrics.available, Some(1024 * MIB));
        assert_eq!(app.history.len(), 11);
        assert_eq!(app.scan_at, Some(due));

        // Opening agents or diagnostics forces a fresh scan at once and keeps
        // it live while the panel stays open.
        for (key, overlay) in [('e', Overlay::Agents), ('d', Overlay::Diagnostics)] {
            assert_eq!(press(&mut app, KeyCode::Char(key)), KeyOutcome::Refresh);
            assert_eq!(app.overlay, overlay);
            assert_eq!(app.scan_at, None);
            assert!(scan_due(&app, due));
            for second in 1..=3 {
                fixture.requests.clear();
                fixture.doctor_scans.clear();
                run_cycle(&mut app, &mut fixture, due + Duration::from_secs(second))
                    .expect("live scan cycle");
                assert!(fixture.requests.contains(&"doctor"));
                assert_eq!(fixture.doctor_scans, [true]);
            }
            assert_eq!(press(&mut app, KeyCode::Char(key)), KeyOutcome::Unchanged);
            assert_eq!(app.overlay, Overlay::None);
            assert!(!scan_due(&app, due + Duration::from_secs(4)));
        }

        // Other panels never trigger the scan early.
        for key in ['p', '?', 'i'] {
            assert_eq!(press(&mut app, KeyCode::Char(key)), KeyOutcome::Unchanged);
            assert!(!app.overlay.needs_live_scan());
            assert!(!scan_due(&app, due + Duration::from_secs(4)));
        }
        assert_eq!(fixture.mutations, 0);
    }

    #[test]
    fn intermediate_refresh_updates_vitals_and_preserves_captured_scan() {
        let mut fixture = Fixture::new(vec![job("E1", 1, 512, Phase::Running)]);
        fixture.available = Some(8394 * MIB);
        fixture.diagnostics = vec![
            "cpu_bp=100".to_owned(),
            format!("total_bytes={}", 11671 * MIB),
            "pressure=open".to_owned(),
            "process_scan=complete".to_owned(),
            "external_builds=1".to_owned(),
            "agent=claude path=covered herdr=yes".to_owned(),
            format!("external=tsc rss_bytes={} agent=claude", 312 * MIB),
        ];
        let mut app = App::default();
        let start = Instant::now();
        run_cycle(&mut app, &mut fixture, start).expect("initial scan");
        assert_eq!(fixture.doctor_scans, [true]);
        assert_eq!(app.metrics.cpu_bp, Some(100));
        assert_eq!(app.diagnostic_view.process_scan, ProcessScan::Complete);
        assert_eq!(app.diagnostic_view.external_builds, Some(1));
        assert_eq!(app.diagnostic_view.agents.len(), 1);
        assert_eq!(app.diagnostic_view.externals.len(), 1);
        assert_eq!(app.scan_at, Some(start));

        // Intermediate ticks carry fresh daemon vitals without a fresh scan.
        // Even if the response has no scan lines or carries placeholders, the
        // captured scan must remain overlaid and vitals/history must advance.
        for second in 1..=2u64 {
            fixture.doctor_scans.clear();
            fixture.available = Some((8394 - second) * MIB);
            fixture.diagnostics = vec![
                format!("cpu_bp={}", 100 + second * 10),
                format!("total_bytes={}", 11671 * MIB),
                "pressure=open".to_owned(),
            ];
            if second == 2 {
                fixture.diagnostics.push("process_scan=unknown".to_owned());
                fixture
                    .diagnostics
                    .push("external_builds=unknown".to_owned());
            }
            run_cycle(&mut app, &mut fixture, start + Duration::from_secs(second))
                .expect("intermediate refresh");
            assert_eq!(fixture.doctor_scans, [false]);
            assert_eq!(app.scan_at, Some(start));
            assert_eq!(app.metrics.cpu_bp, Some(100 + second * 10));
            assert_eq!(app.metrics.available, Some((8394 - second) * MIB));
            assert_eq!(app.history.len(), 1 + second as usize);
            assert_eq!(app.diagnostic_view.process_scan, ProcessScan::Complete);
            assert_eq!(app.diagnostic_view.external_builds, Some(1));
            assert_eq!(app.diagnostic_view.agents.len(), 1);
            assert_eq!(app.diagnostic_view.agents[0].name, "claude");
            assert_eq!(app.diagnostic_view.externals.len(), 1);
            let diagnostics = &app.doctor.as_ref().expect("doctor view").diagnostics;
            assert_eq!(
                diagnostics
                    .iter()
                    .filter(|line| line.starts_with("process_scan="))
                    .count(),
                1
            );
            assert!(diagnostics.contains(&"process_scan=complete".to_owned()));
            assert!(!diagnostics.contains(&"process_scan=unknown".to_owned()));
            assert!(diagnostics.contains(&format!("cpu_bp={}", 100 + second * 10)));
        }

        // A due scan replaces the captured scan with the new reading.
        fixture.doctor_scans.clear();
        fixture.available = Some(4096 * MIB);
        fixture.diagnostics = vec![
            "cpu_bp=999".to_owned(),
            format!("total_bytes={}", 11671 * MIB),
            "pressure=open".to_owned(),
            "process_scan=partial".to_owned(),
            "external_builds=0".to_owned(),
            "agent=codex path=missing herdr=no".to_owned(),
        ];
        let due = start + DOCTOR_INTERVAL;
        run_cycle(&mut app, &mut fixture, due).expect("due scan");
        assert_eq!(fixture.doctor_scans, [true]);
        assert_eq!(app.scan_at, Some(due));
        assert_eq!(app.history.len(), 4);
        assert_eq!(app.metrics.cpu_bp, Some(999));
        assert_eq!(app.metrics.available, Some(4096 * MIB));
        assert_eq!(app.diagnostic_view.process_scan, ProcessScan::Partial);
        assert_eq!(app.diagnostic_view.external_builds, Some(0));
        assert_eq!(app.diagnostic_view.externals.len(), 0);
        assert_eq!(app.diagnostic_view.agents.len(), 1);
        assert_eq!(app.diagnostic_view.agents[0].name, "codex");
    }

    #[test]
    fn doctor_failures_retry_on_the_next_refresh() {
        let mut fixture = rich_fixture();
        let mut app = App::default();
        let start = Instant::now();
        run_cycle(&mut app, &mut fixture, start).expect("first cycle");
        fixture.doctor_host = Some(OTHER_HOST.to_owned());
        let due = start + DOCTOR_INTERVAL;
        run_cycle(&mut app, &mut fixture, due).expect_err("doctor host mismatch");
        // The failed reading is not recorded, so the next cycle retries.
        assert_eq!(app.scan_at, Some(start));
        assert!(scan_due(&app, due + Duration::from_secs(1)));
    }

    #[test]
    fn overlays_are_mutually_exclusive_and_share_one_key_map() {
        let mut fixture = rich_fixture();
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("refresh");
        let panels = [
            ('?', Overlay::Help),
            ('h', Overlay::Help),
            ('p', Overlay::Performance),
            ('d', Overlay::Diagnostics),
            ('D', Overlay::Diagnostics),
            ('e', Overlay::Agents),
            ('E', Overlay::Agents),
            ('i', Overlay::Integrations),
            ('I', Overlay::Integrations),
        ];
        for (from, first) in panels {
            for (to, second) in panels {
                app.overlay = Overlay::None;
                press(&mut app, KeyCode::Char(from));
                assert_eq!(app.overlay, first, "{from}");
                press(&mut app, KeyCode::Char(to));
                // The same panel toggles closed; any other replaces it.
                let expected = if first == second {
                    Overlay::None
                } else {
                    second
                };
                assert_eq!(app.overlay, expected, "{from} then {to}");

                // Groups and Settings open from every state without moving
                // the selection or closing the visible panel.
                let selected = app.selected;
                assert_eq!(press(&mut app, KeyCode::Char('g')), KeyOutcome::OpenGroups);
                assert_eq!(
                    press(&mut app, KeyCode::Char('s')),
                    KeyOutcome::OpenSettings
                );
                assert_eq!(app.selected, selected);
                assert_eq!(app.overlay, expected);
                assert!(!app.quit);
            }
        }

        // Esc closes the open panel first and quits only from the job view.
        app.overlay = Overlay::None;
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.overlay, Overlay::Performance);
        assert_eq!(press(&mut app, KeyCode::Esc), KeyOutcome::Unchanged);
        assert_eq!(app.overlay, Overlay::None);
        assert!(!app.quit);
        assert_eq!(press(&mut app, KeyCode::Esc), KeyOutcome::Quit);
        assert!(app.quit);

        // `q` quits from inside a panel; other Ctrl chords are ignored.
        let mut app = App::default();
        run_refresh(&mut app, &mut fixture).expect("refresh");
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)
            ),
            KeyOutcome::Unchanged
        );
        assert_eq!(press(&mut app, KeyCode::Char('q')), KeyOutcome::Quit);
        assert_eq!(fixture.mutations, 0);
    }

    #[test]
    fn home_end_jump_and_help_text_matches_the_key_map() {
        let mut fixture = rich_fixture();
        let mut app = App::new(Theme::plain());
        run_refresh(&mut app, &mut fixture).expect("refresh");
        assert_eq!(press(&mut app, KeyCode::End), KeyOutcome::SelectionChanged);
        assert_eq!(app.selected, Some(3));
        assert_eq!(press(&mut app, KeyCode::Home), KeyOutcome::SelectionChanged);
        assert_eq!(app.selected, Some(0));
        for letter in ['g', 'G'] {
            assert_ne!(
                press(&mut app, KeyCode::Char(letter)),
                KeyOutcome::SelectionChanged
            );
            assert_eq!(app.selected, Some(0));
        }

        press(&mut app, KeyCode::Char('?'));
        let mut help = String::new();
        for _ in 0..30 {
            help.push_str(&render_text(&mut app, 120, 40));
            scroll_details(&mut app, DETAIL_STEP);
        }
        assert!(help.contains("Home/End  first/last job"));
        assert!(help.contains("g  Groups"));
        assert!(help.contains("Esc  close panel, then quit"));
        assert!(!help.contains("g/G"));
        assert!(help.contains("opening e or d scans at once"));
        for width in [200, 120, 100, 80, 60, 40] {
            for demo in [false, true] {
                let footer = footer_text(width, demo);
                assert!(!footer.contains("g/G"), "{footer}");
                assert!(!footer.contains("jump"), "{footer}");
            }
        }

        // Performance shares the help scroll but renders its own report.
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.overlay, Overlay::Performance);
        assert_eq!(app.help_scroll, 0);
        assert!(!app.performance.is_empty());
        let report = render_text(&mut app, 120, 40);
        assert!(report.contains("LOCAL SNAPSHOT"));
        assert!(!report.contains("NAVIGATION"));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.overlay, Overlay::None);
    }
}
