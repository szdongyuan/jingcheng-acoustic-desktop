//! Registered WAVs and a disposable process speaking the real AI protocol.
use super::*;
use crate::develop_import_audio::{self, ImportIds};
use jingchen_backend::develop_capture_audio::{
    DevelopAudioSpec, DevelopAudioWriter, ProjectedChunk,
};
use jingchen_backend::record_analysis::imported::{
    ChannelAssignment, ImportFrameRange, ImportRequest, ImportedSource,
};
use jingchen_backend::wav_store::{FinishMode, WavSpec, WavStore};
use rusqlite::{params, Connection};
use std::fs;

pub(crate) const RATE: u32 = 8_000;
const LIMITS: &str =
    r#"[{"kind":"upper","points":[{"freq":100.0,"limit":120.0},{"freq":3000.0,"limit":120.0}]}]"#;

pub(crate) fn steady_samples(segmented: bool) -> Vec<f32> {
    (0..8 * RATE)
        .map(|frame| {
            if segmented && frame % (2 * RATE) >= 18 * RATE / 10 {
                return 0.0;
            }
            (0.125 * (std::f64::consts::TAU * 1_500.0 * f64::from(frame) / f64::from(RATE)).sin())
                as f32
        })
        .collect()
}

pub(crate) fn install_passing_ai(db: &Connection, package: &Path) {
    let python = std::env::var_os("JINGCHEN_AI_TEST_PYTHON")
        .map(std::path::PathBuf::from)
        .into_iter()
        .chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|directory| directory.join("python.exe")),
        )
        .find(|path| path.is_absolute() && path.is_file())
        .expect("local Python required for the AI protocol fixture");
    fs::create_dir(package).unwrap();
    fs::write(
        package.join("mock.py"),
        r#"
import argparse, json, time, wave
from pathlib import Path
parser = argparse.ArgumentParser()
parser.add_argument('--request', required=True)
parser.add_argument('--response', required=True)
parser.add_argument('--artifacts-dir', required=True)
args = parser.parse_args()
request = json.loads(Path(args.request).read_text(encoding='utf-8'))
segment = request['segments'][0]
assert segment['duration_ms'] == 8000, segment['duration_ms']
assert Path(segment['audio_path']).is_file(), segment['audio_path']
package = Path(__file__).parent
(package / 'started').touch()
release = package / 'release'
deadline = time.monotonic() + 12
while not release.is_file():
    assert time.monotonic() < deadline, 'test never released the AI process'
    time.sleep(0.01)
result = {'ai_label': 'PASS'}
if release.read_text(encoding='utf-8') == 'pass':
    result['score'] = 0.95
Path(args.response).write_text(json.dumps({
    'protocol_version': 1, 'request_id': request['request_id'],
    'test_run_id': request['test_run_id'], 'audio_id': segment['segment_id'],
    'toolchain_id': request['toolchain_id'], 'ai_result': result,
}), encoding='utf-8')
"#,
    )
    .unwrap();
    let command =
        crate::ai_runtime::command_line(&[python.into_os_string(), "-I".into(), "mock.py".into()])
            .unwrap();
    let command = String::from_utf16(&command[..command.len() - 1]).unwrap();
    db.execute_batch("CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY, display_name TEXT, version TEXT,
        entrypoint TEXT, package_dir TEXT, protocol_version INTEGER, execution_mode TEXT,
        default_timeout_ms INTEGER, params_json TEXT, enabled INTEGER, updated_time TEXT);
        CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY, config_id INTEGER,
            enabled INTEGER, toolchain_id TEXT, timeout_ms INTEGER);
        INSERT INTO test_config_ai_binding_table VALUES (1,1,1,'steady-fixture',15000);").unwrap();
    db.execute(
        "INSERT INTO ai_toolchain_table VALUES ('steady-fixture','Fixture','1',?1,?2,1,
        'oneshot_process',15000,'{\"decision_threshold\":0.5}',1,'fixture')",
        params![command, package.to_str().unwrap()],
    )
    .unwrap();
}

struct Fixture {
    _directory: tempfile::TempDir,
    config: std::path::PathBuf,
    runs: std::path::PathBuf,
    package: std::path::PathBuf,
    ids: ImportIds,
}

impl Fixture {
    fn new(imported: bool, segmented: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let config = root.join("settings.db");
        let runs = root.join("run_v2.db");
        let package = root.join("ai_package");
        let config_db = Connection::open(&config).unwrap();
        install_passing_ai(&config_db, &package);
        crate::develop_import_rpc::tests::install_stereo_calibration(&config_db);
        config_db.execute_batch("CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
            CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,config_name TEXT,selected_channels TEXT,
                input_hardware_device_id INTEGER,input_device_samplerate REAL,analysis_duration REAL,
                analysis_window_offset_ms INTEGER,record_duration REAL,fault_types_json TEXT,manual_judgment_buttons_visible INTEGER);
            INSERT INTO test_config_table VALUES (1,'steady fixture','[0]',1,8000,8.0,0,8.0,'[]',0);
            CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER,
                fft_golden_mode TEXT,fft_band_limits TEXT,steady_segment_config_json TEXT,stft_score_enabled INTEGER);").unwrap();
        config_db
            .execute(
                "INSERT INTO channel_config_table VALUES (1,1,0,'delta',?1,'{\"enabled\":true}',0)",
                [LIMITS],
            )
            .unwrap();
        crate::develop_capture_store::ensure_initialized(&runs).unwrap();
        let ids = ImportIds {
            run_id: crate::develop_capture_rpc::new_uuid().unwrap(),
            audio_id: crate::develop_capture_rpc::new_uuid().unwrap(),
            save_job_id: crate::develop_capture_rpc::new_uuid().unwrap(),
        };
        let samples = steady_samples(segmented);
        let wav = WavSpec {
            sample_rate: RATE,
            channels: 1,
            expected_frames: samples.len() as u64,
        };
        if imported {
            let path = root.join("selected.wav");
            let mut writer = WavStore::create_new(&path, wav).unwrap();
            writer.append(&samples).unwrap();
            assert_eq!(
                writer.finish(FinishMode::Complete).durable_frames,
                wav.expected_frames
            );
            drop(writer);
            let mut source = ImportedSource::open(&path).unwrap();
            let tx = config_db.unchecked_transaction().unwrap();
            let request = ImportRequest {
                start_seconds: 0.0,
                duration_seconds: 8.0,
                use_calibration: true,
                frame_range: Some(ImportFrameRange {
                    start_frame: 0,
                    end_frame: wav.expected_frames,
                }),
                assignments: vec![ChannelAssignment::Config {
                    wav_channel: 0,
                    config_channel: 0,
                }],
            };
            let frozen = develop_import_audio::freeze(
                &tx,
                &root,
                1,
                None,
                source.info(),
                &request,
                &Ok(None),
                &|| false,
            )
            .unwrap();
            tx.commit().unwrap();
            develop_import_audio::prepare(&runs, ids.clone(), &mut source, frozen, &|| false)
                .unwrap()
                .commit(&|| false, || Ok(()))
                .unwrap();
            let source =
                develop_import_analysis::open(&runs, &ids.run_id, &ids.audio_id, &|| false)
                    .unwrap();
            assert_eq!(source.golden_references().unwrap()["state"], "unavailable");
        } else {
            let tx = config_db.unchecked_transaction().unwrap();
            let tool =
                crate::develop_capture_plan::freeze_toolchain(&tx, "steady-fixture", None).unwrap();
            tx.commit().unwrap();
            let config = json!({"schema":"analysis-input/v1", "workorder":{}, "config":{
                "config_id":1,"input_hardware_device_id":1,"input_device_samplerate":RATE,"selected_channels":[0],
                "channels":[{"channel_index":0,"steady_segment_config":{"enabled":true},"fft_golden_mode":"delta",
                    "fft_band_limits":serde_json::from_str::<Value>(LIMITS).unwrap(),"stft_score_enabled":false}],
            }, "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":[0]}, "analysis":{
                "window_start_seconds":0.0,"window_end_seconds":8.0,"algorithm_revision":"legacy-judgment/v1",
                "execution_timeout_seconds":30.0,"queue_timeout_seconds":null,"toolchain":tool,
            }});
            let hardware = json!({"hardware_id":"1","alias":"Fixture"});
            let binding = json!({"hardware_id":"1","binding_revision":"7","sample_rate_hz":RATE,"channel_count":1});
            let calibration =
                json!({"hardware_id":1,"calibration_revision":1,"channels":[[0,true,1,94.0]]});
            let spec = DevelopAudioSpec {
                run_id: ids.run_id.clone(),
                audio_id: ids.audio_id.clone(),
                save_job_id: ids.save_job_id.clone(),
                source_identity: crate::develop_capture_plan::capture_source_identity(
                    1,
                    7,
                    &ids.run_id,
                ),
                source_generation: 42,
                wav,
                source_channels: vec![0],
                calibration_trailer: Vec::new(),
                context: json!({"config":config,"hardware":hardware,"binding":binding,
                    "calibration":calibration,"frame_origin":"resident_cursor"}),
            };
            let mut writer =
                DevelopAudioWriter::create(&root, "STEADY.WAV", spec, 512 * 1024).unwrap();
            let identity = writer.identity().clone();
            writer.activate(&identity).unwrap();
            writer
                .bind_window(
                    100,
                    json!({"mode":"resident_cursor","trigger_clock_verified":false}),
                )
                .unwrap();
            writer
                .append_projected(
                    ProjectedChunk {
                        source_generation: 42,
                        first_source_frame: 100,
                        samples: Arc::from(samples),
                    },
                    &|| false,
                )
                .unwrap();
            writer.seal_complete().unwrap();
            drop(writer);
            let db = Connection::open(&runs).unwrap();
            db.execute("INSERT INTO run(run_id,ingress_kind,trigger_source,state,causal_revision,config_id,hardware_id,
                config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,judgment_source,accepted_at,updated_at)
                VALUES (?1,'CAPTURED','MANUAL','ACTIVE',0,1,1,?2,?3,?4,'NONE','2026-01-01','2026-01-01')",
                params![ids.run_id, config.to_string(), json!({"managed_input":hardware,"native_binding":binding,
                    "capture_artifacts":identity}).to_string(), calibration.to_string()]).unwrap();
            db.execute("INSERT INTO audio(audio_id,save_job_id,run_id,source_kind,source_identity,content_revision,final_path,
                container_format,sample_rate_hz,channel_count,frame_count,duration_ms,byte_size,closed_verified_at,created_at)
                VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,'WAV_IEEE_FLOAT',?6,1,?7,8000,?8,'2026-01-01','2026-01-01')",
                params![ids.audio_id, ids.save_job_id, ids.run_id, identity.source_identity, identity.logical_wav_path.to_str().unwrap(),
                    RATE, wav.expected_frames, fs::metadata(&identity.logical_wav_path).unwrap().len()]).unwrap();
        }
        Self {
            _directory: directory,
            config,
            runs,
            package,
            ids,
        }
    }

    fn assert_db(&self, expected: &str, verdict: Option<&str>, error: Option<&str>) {
        let db = Connection::open(&self.runs).unwrap();
        let run: (Option<String>, String) = db
            .query_row(
                "SELECT judgment,judgment_source FROM run WHERE run_id=?1",
                [&self.ids.run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(run.0.as_deref(), verdict);
        assert_eq!(
            run.1,
            if verdict.is_some() {
                "AUTOMATIC"
            } else {
                "NONE"
            }
        );
        let attempt = db.query_row("SELECT attempt_id,state,judgment,error_code,result_payload_json FROM analysis_attempt WHERE run_id=?1", [&self.ids.run_id],
            |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,
                 row.get::<_,Option<String>>(3)?,row.get::<_,Option<String>>(4)?))).unwrap();
        assert_eq!(attempt.1, expected);
        assert_eq!(attempt.2.as_deref(), verdict);
        assert_eq!(attempt.3.as_deref(), error);
        if let Some(verdict) = verdict {
            let result = crate::develop_run_judgment::read_saved_result::<Value>(
                &self.runs,
                &attempt.4.unwrap(),
                &attempt.0,
                verdict,
                12 * 1024 * 1024,
                &|| false,
            )
            .unwrap()
            .result;
            assert_eq!(result["review"]["ai_result"]["status"], "success");
            assert_eq!(result["review"]["ai_result"]["passed"], true);
            assert_eq!(
                result["summary_payload"]["steady_segment"]["status"],
                "failed"
            );
        } else {
            assert!(attempt.4.is_none());
        }
    }
}

fn exercise_publication(imported: bool) {
    for (segmented, response) in [(false, "pass"), (false, "missing"), (true, "pass")] {
        let fixture = Fixture::new(imported, segmented);
        let mut jobs = AnalysisJobs::default();
        let resources = Arc::new(RuntimeResources::default());
        let mut gate = DeviceWriteGate::new().unwrap();
        gate.revoke_session().unwrap();
        let request = json!({"run_id":fixture.ids.run_id,"audio_id":fixture.ids.audio_id});
        jobs.start(
            AnalysisInputPaths {
                configuration: &fixture.config,
                runs: &fixture.runs,
            },
            &request,
            1,
            Arc::new(Mutex::new(gate)),
            &resources,
            if imported {
                AnalysisMode::Imported
            } else {
                AnalysisMode::Manual
            },
        )
        .unwrap();
        let status = || {
            jobs.status_for_run(1, &request["run_id"], &request["audio_id"])
                .unwrap()
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        if !segmented {
            while !fixture.package.join("started").is_file() {
                assert!(
                    !jobs.finished() && Instant::now() < deadline,
                    "expected AI to start: {}",
                    status()
                );
                thread::sleep(Duration::from_millis(10));
            }
            fixture.assert_db("RUNNING", None, None);
        }
        fs::write(fixture.package.join("release"), response).unwrap();
        while !jobs.finished() {
            assert!(
                Instant::now() < deadline,
                "worker did not settle: {}",
                status()
            );
            thread::sleep(Duration::from_millis(10));
        }
        if segmented {
            assert_eq!(status()["phase"], "failed", "{}", status());
            fixture.assert_db("FAILED", None, Some(golden_error("unused").0));
            assert!(
                !fixture.package.join("started").exists(),
                "missing goldens must block even configured passing AI"
            );
        } else if response == "pass" {
            assert_eq!(status()["phase"], "succeeded", "{}", status());
            fixture.assert_db("SUCCEEDED", Some("FAIL"), None);
        } else {
            assert_eq!(status()["phase"], "no_result", "{}", status());
            fixture.assert_db("NO_RESULT", None, Some("ANALYSIS_AI_NO_RESULT"));
        }
        jobs.shutdown();
    }
}

#[test]
fn review_round1_captured_worker_publishes_only_verified_steady_failure() {
    exercise_publication(false);
}

#[test]
fn review_round1_imported_worker_publishes_only_verified_steady_failure() {
    exercise_publication(true);
}
