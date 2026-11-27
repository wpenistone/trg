use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use trg::{Actuator, FlightConfig, Policy};

use crate::dispatch::DecisionTrace;
use crate::hardware::HardwareProfile;
use crate::peer::PeerMesh;
use crate::sensors::SensorSource;
use crate::shared::{DEFAULT_SENSOR_TTL, Host};
use crate::topology::Topology;

type TraceCallback = Arc<dyn Fn(&DecisionTrace) + Send + Sync>;

/// Builder for [`Host`] startup probing, policy, peer mesh, flight recording, and calibration persistence.
#[derive(Clone)]
pub struct HostConfig {
    /// Start on instant topology-only [`HardwareProfile::current`] instead of blocking on probes.
    pub fast_startup: bool,
    /// Warm full hardware microbenchmarks on a background thread when `fast_startup` is enabled.
    pub warm_hardware_bg: bool,
    /// Optional cross-process coordination namespace (zero-daemon [`PeerMesh`]).
    pub peer_namespace: Option<String>,
    /// Bounded delta-state flight-recorder settings (enabled by default).
    pub flight_config: Option<FlightConfig>,
    /// Optional directory where compact `.trgl` binary traces are written when incidents fire.
    pub incident_dir: Option<PathBuf>,
    /// Optional file path for loading/saving warm calibration snapshots.
    pub calibration_path: Option<PathBuf>,
    /// Automatically persist learned calibration to `calibration_path` when the last `Host` handle drops.
    pub auto_save_calibration: bool,
    /// Initial operating [`Policy`] shaping urgency, power, memory, and SLO budgets.
    pub policy: Policy,
    /// Minimum interval between full OS `SystemSnap` polls on hot paths (`Duration::ZERO` disables caching).
    pub sensor_ttl: Duration,
    peer_mesh: Option<Arc<PeerMesh>>,
    sensor_sources: Vec<Arc<dyn SensorSource>>,
    on_reclaim: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    on_trace: Option<TraceCallback>,
}

impl std::fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostConfig")
            .field("fast_startup", &self.fast_startup)
            .field("warm_hardware_bg", &self.warm_hardware_bg)
            .field("peer_namespace", &self.peer_namespace)
            .field("flight_config", &self.flight_config)
            .field("incident_dir", &self.incident_dir)
            .field("calibration_path", &self.calibration_path)
            .field("auto_save_calibration", &self.auto_save_calibration)
            .field("policy", &self.policy)
            .field("sensor_sources", &self.sensor_sources.len())
            .field("has_on_reclaim", &self.on_reclaim.is_some())
            .field("has_on_trace", &self.on_trace.is_some())
            .finish()
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            fast_startup: false,
            warm_hardware_bg: false,
            peer_namespace: None,
            flight_config: Some(FlightConfig::default()),
            incident_dir: None,
            calibration_path: None,
            auto_save_calibration: false,
            policy: Policy::default(),
            sensor_ttl: DEFAULT_SENSOR_TTL,
            peer_mesh: None,
            sensor_sources: Vec::new(),
            on_reclaim: None,
            on_trace: None,
        }
    }
}

impl HostConfig {
    /// Create a default configuration with bounded delta flight recording enabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable instant startup (`<1ms`, using cached calibration profile if loaded, else topology-only).
    pub fn fast_startup(mut self) -> Self {
        self.fast_startup = true;
        self
    }

    /// Run full hardware calibration on a background thread after fast startup.
    pub fn warm_hardware_in_background(mut self, enabled: bool) -> Self {
        self.warm_hardware_bg = enabled;
        self
    }

    /// Join a zero-daemon cross-process [`PeerMesh`] under `namespace`.
    pub fn peer_mesh(mut self, namespace: impl Into<String>) -> Self {
        self.peer_namespace = Some(namespace.into());
        self
    }

    /// Attach an already-opened [`PeerMesh`] (e.g. from [`PeerMesh::join_at`]).
    pub fn with_peer_mesh(mut self, peer: PeerMesh) -> Self {
        self.peer_mesh = Some(Arc::new(peer));
        self
    }

    /// Configure the bounded delta-state [`trg::FlightRecorder`] (`None` disables recording).
    pub fn flight_recorder(mut self, config: Option<FlightConfig>) -> Self {
        self.flight_config = config;
        self
    }

    /// Automatically write compact binary `.trgl` + `.json` snapshots to `dir` when incidents fire.
    pub fn incident_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.incident_dir = Some(dir.into());
        self
    }

    /// Auto-load calibration (hardware profile + router/USL/op baselines) from `path` if it exists.
    pub fn calibration_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.calibration_path = Some(path.into());
        self
    }

    /// Persist learned calibration back to `calibration_path` automatically on graceful drop.
    pub fn auto_save_calibration(mut self, enabled: bool) -> Self {
        self.auto_save_calibration = enabled;
        self
    }

    /// Set the initial operating [`Policy`] (preset + budgets).
    pub fn policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Set how long OS system sensor snapshots are reused on hot paths (`Duration::ZERO` disables caching).
    pub fn sensor_ttl(mut self, ttl: Duration) -> Self {
        self.sensor_ttl = ttl;
        self
    }

    /// Attach a custom [`SensorSource`] (e.g. GPU, network, DB pool) to the built host.
    pub fn sensor_source(mut self, source: Arc<dyn SensorSource>) -> Self {
        self.sensor_sources.push(source);
        self
    }

    /// Attach a post-trim allocator purge hook (e.g. `malloc_trim(0)` / `mi_collect(true)`).
    pub fn on_reclaim(mut self, hook: Arc<dyn Fn(usize) + Send + Sync>) -> Self {
        self.on_reclaim = Some(hook);
        self
    }

    /// Attach a causal observability listener invoked after each governed dispatch.
    pub fn on_trace(mut self, hook: TraceCallback) -> Self {
        self.on_trace = Some(hook);
        self
    }

    /// Build a configured [`Host`] with initial `actuators`.
    pub fn build(self, actuators: impl IntoIterator<Item = Actuator>) -> Host {
        let mut loaded_text: Option<String> = None;
        if let Some(ref path) = self.calibration_path
            && let Ok(text) = std::fs::read_to_string(path)
        {
            if let Some(hw) = HardwareProfile::from_snapshot(&text) {
                let live = Topology::detect();
                if hw.logical_cores == live.logical_cores
                    && hw.physical_cores == live.physical_cores
                    && hw.performance_cores == live.performance_cores
                    && hw.efficiency_cores == live.efficiency_cores
                {
                    let _ = HardwareProfile::install(hw);
                }
            }
            loaded_text = Some(text);
        }

        let profile = if self.fast_startup {
            if self.warm_hardware_bg {
                HardwareProfile::warm_in_background();
            }
            HardwareProfile::current()
        } else {
            HardwareProfile::probe()
        };

        let peer = self.peer_mesh.or_else(|| {
            self.peer_namespace
                .as_deref()
                .and_then(PeerMesh::join)
                .map(Arc::new)
        });

        let save_path = self
            .auto_save_calibration
            .then(|| self.calibration_path.clone())
            .flatten();

        let host = Host::from_parts(
            actuators,
            profile,
            peer,
            self.flight_config,
            self.incident_dir,
            self.policy,
            save_path,
            self.sensor_ttl,
        );
        for src in self.sensor_sources {
            host.register_sensor_source(src);
        }
        if let Some(hook) = self.on_reclaim {
            host.set_on_reclaim(hook);
        }
        if let Some(hook) = self.on_trace {
            host.set_on_trace(hook);
        }
        if let Some(text) = loaded_text {
            host.import_calibration(&text);
        }
        host
    }
}
