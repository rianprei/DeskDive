//! Frente 7 proof harness: decide one click through the real
//! `[click]` config + gate + audit, and only on AllowAutonomous
//! execute it with xdotool at the given coordinates.
//!
//! Usage: click_gate_proof <config.toml> <app_id> <label> <x> <y>
//! Prints `decision=allow|confirm:<reason>|deny:<reason>`. A
//! long-lived gate (rate-limit across clicks) is the daemon's job;
//! pass `--burst N` to decide N clicks in one process instead.

use deskdive::{
    config::AppConfig,
    control::{
        click_gate::{ClickGate, ClickRequest, Decision, audit_line},
        click_wiring,
    },
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let burst: usize = if args.len() == 7 && args[5] == "--burst" {
        args[6].parse().expect("burst count")
    } else {
        1
    };
    let (config_path, app, label) = (&args[0], &args[1], &args[2]);
    let x: i32 = args[3].parse().expect("x");
    let y: i32 = args[4].parse().expect("y");
    let config = AppConfig::from_file(config_path).expect("config loads");
    let click = config.click.expect("[click] section present");
    let audit = click.audit_file();
    let mut gate = ClickGate::new(click.gate_config());
    for _ in 0..burst {
        let request = ClickRequest {
            app,
            label,
            x,
            y,
            title_ambiguous: false,
            kill_switch_active: click_wiring::kill_switch_active(),
        };
        let now = click_wiring::now_ms();
        let decision = gate.decide(&request, now);
        if let Some(path) = &audit {
            click_wiring::append_audit(path, &audit_line(now / 1000, &request, &decision))
                .expect("audit append");
        }
        match &decision {
            Decision::AllowAutonomous => {
                println!("decision=allow");
                let status = std::process::Command::new("xdotool")
                    .args(["mousemove", &x.to_string(), &y.to_string(), "click", "1"])
                    .status()
                    .expect("xdotool runs");
                assert!(status.success(), "xdotool click failed");
            }
            Decision::RequireConfirm(reason) => println!("decision=confirm:{reason}"),
            Decision::Deny(reason) => println!("decision=deny:{reason}"),
        }
    }
}
