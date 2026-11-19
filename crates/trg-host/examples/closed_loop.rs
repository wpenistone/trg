use std::sync::Arc;

use trg::{Actuator, Claim, Focus, Log};
use trg_host::{FlightConfig, HostConfig, SpeculativeJob, Task, WorkStep};

fn main() {
    let tmp = std::env::temp_dir().join("governor-closed-loop-demo");
    let cal_path = tmp.join("calibration.txt");
    let inc_dir = tmp.join("incidents");

    let host = HostConfig::new()
        .fast_startup()
        .warm_hardware_in_background(true)
        .peer_mesh("governor_demo")
        .flight_recorder(Some(FlightConfig {
            max_frames: 256,
            keyframe_interval: 32,
            pressure_deadband: 0.01,
            effort_swing_trigger: 0.25,
            max_incidents: 32,
        }))
        .incident_dir(&inc_dir)
        .calibration_path(&cal_path)
        .build([
            Actuator::new("search", "cpu", 1.0, 0.25),
            Actuator::new("indexer", "cpu", 1.0, 0.25),
        ]);

    // 1. Submit speculative pre-warming backed by a self-settling ArtifactSlot.
    let slot = host.artifact_slot::<String>("prewarm_index", 3.0);
    let slot_bg = Arc::clone(&slot);
    host.submit_speculative(SpeculativeJob::new(
        "prewarm_index",
        Claim::named("prewarm_index")
            .future_saving(3.0)
            .reusability(4.0)
            .cancelability(1.0),
        move |token| {
            if token.should_yield() {
                return WorkStep::More { completed_units: 0 };
            }
            slot_bg.store(String::from("warm-index-v1"));
            WorkStep::Done {
                completed_units: 500,
            }
        },
    ));

    // 2. Harvest idle slack in the background.
    if let Some(outcome) = host.harvest_slack_once() {
        println!(
            "harvested slack: job={} effort={:.3} finished={}",
            outcome.job_id, outcome.effort, outcome.finished
        );
    }

    // 3. Interactive task consumes pre-warmed artifact (auto-settles positive fidelity!).
    let result = host.run(Task::interactive("search", "query", 500), |ctx| {
        let hit = slot.take();
        (ctx.threads, hit)
    });
    println!(
        "interactive query: threads={} cache_hit={:?}",
        result.0, result.1
    );

    // 4. Trigger a focus-debt incident and inspect compact binary vs ASCII log size.
    let claim = [Claim::named("live_query").visibility(2.0).on("search")];
    for _ in 0..40 {
        host.decide(&claim, &[]);
    }
    host.decide_focus(&claim, &[], Some(&Focus::on("search", 2.5)));

    let compact = host.flight_recorder_binary();
    let log = Log::decode_compact(&compact).expect("decode compact");
    let ascii = log.encode();
    println!(
        "flight recorder: compact={}B vs ascii={}B ({:.1}x smaller)",
        compact.len(),
        ascii.len(),
        ascii.len() as f64 / compact.len().max(1) as f64
    );
    println!("summary_json: {}", host.flight_summary_json());

    let _ = host.save_calibration(&cal_path);
    let _ = std::fs::remove_dir_all(&tmp);
}
