//! The measured intervals of `measurements/f4-product/conditions.md`. Each
//! function runs one operation once and returns what happened: a duration and
//! an outcome. Nothing is retried, no limit is raised and no latency is asserted.
use super::{
    artifact::{ProductArtifact, hash_pass},
    env::IsolatedEnv,
    launch::ProductLaunch,
    measure::{Outcome, Sample, ms},
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub struct Recorder {
    pub profile: String,
    pub condition: &'static str,
    pub samples: Vec<Sample>,
    pub seq: usize,
}
impl Recorder {
    pub fn new(profile: &str, condition: &'static str) -> Self {
        Self {
            profile: profile.into(),
            condition,
            samples: Vec::new(),
            seq: 0,
        }
    }
    fn push(
        &mut self,
        n: usize,
        interval: &'static str,
        d: Duration,
        outcome: Outcome,
        note: String,
    ) {
        self.seq += 1;
        self.samples.push(Sample {
            condition: self.condition,
            interval,
            profile: self.profile.clone(),
            n,
            millis: ms(d),
            outcome,
            note: format!("seq={} {note}", self.seq).trim().to_owned(),
        });
    }
}

fn outcome<T, E: std::fmt::Display>(r: &Result<T, E>) -> Outcome {
    match r {
        Ok(_) => Outcome::Ok,
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

pub fn describe_probe_run(rec: &mut Recorder, n: usize, artifact: &ProductArtifact) {
    let start = Instant::now();
    let result = artifact.describe();
    rec.push(
        n,
        "describe_probe_run",
        start.elapsed(),
        outcome(&result),
        String::new(),
    );
}

pub fn hash_unit(rec: &mut Recorder, n: usize, artifact: &ProductArtifact) {
    let result = hash_pass(&artifact.path);
    let (d, o) = match &result {
        Ok(d) => (*d, Outcome::Ok),
        Err(e) => (Duration::ZERO, Outcome::Failed(e.to_string())),
    };
    rec.push(n, "hash_pass", d, o, String::new());
}

/// Product spawned through its ordinary entry, until its readiness line.
pub fn cold_spawn_to_ready(rec: &mut Recorder, n: usize, artifact: &ProductArtifact) {
    let env = IsolatedEnv::new();
    let provider = super::wire::MockProvider::scripted(vec![]);
    env.write_product_config(&provider.base_url(), super::launch::KEY_ENV);
    let launched = ProductLaunch::new(artifact, &env).start();
    let mut product = match launched {
        Ok(p) => p,
        Err(e) => {
            rec.push(
                n,
                "cold_spawn_to_ready",
                Duration::ZERO,
                Outcome::Failed(e.to_string()),
                String::new(),
            );
            return;
        }
    };
    let started = product.started;
    let ready = product.wait_ready_event();
    let (d, o) = match &ready {
        Ok(r) => (r.at.saturating_duration_since(started), Outcome::Ok),
        Err(e) => (started.elapsed(), Outcome::Failed(format!("{e}"))),
    };
    rec.push(n, "cold_spawn_to_ready", d, o, String::new());
    let (report, footprint) = product.stop();
    assert!(report.orphans.is_empty(), "{:?}", report.orphans);
    drop(env);
    assert!(footprint.remains().is_empty());
}

/// A byte-identical copy of the artifact at a new path (new inode), verified
/// like any artifact. A sealed product is copied as its whole closure (the core
/// is never copied alone). A measurement-only artifact is copied as a core
/// and manifest, then the prepared guard is bound to that exact private ELF.
pub fn fresh_copy(artifact: &ProductArtifact, dir: &Path) -> ProductArtifact {
    if let Some(sealed) = &artifact.sealed {
        let copied = sealed
            .copy_closure_into(dir)
            .unwrap_or_else(|reason| panic!("copy the sealed closure: {reason}"));
        return ProductArtifact::from_sealed(&copied, &|name| std::env::var_os(name))
            .expect("the closure copy verifies");
    }
    let copy = dir.join("evorch-core");
    std::fs::copy(&artifact.path, &copy).expect("copy the artifact");
    test_support::guard_bundle::bind_copy(&copy, "core").expect("bind measurement-only copy");
    let mut manifest = artifact.manifest.clone();
    manifest.artifact = "evorch-core".into();
    let path = dir.join("manifest.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    ProductArtifact::open(&path, &|name| std::env::var_os(name)).expect("the copy verifies")
}

/// One position of the fixed order of conditions.md.
pub fn one_round(rec: &mut Recorder, n: usize, artifact: &ProductArtifact) {
    rec.seq = 0;
    describe_probe_run(rec, n, artifact);
    hash_unit(rec, n, artifact);
    cold_spawn_to_ready(rec, n, artifact);
}
