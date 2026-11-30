
- **[Step 2/implement_tdd]** `rust-backend/src/develop_station_worker.rs:555` — imports a module gated behind `production-audio` at `rust-backend/src/main.rs:100` when running `cargo test` without `--features production-audio` on Windows — default-feature test builds fail unless `--features production-audio` is enabled — gate or provide the fallback stub in `develop_station_worker.rs`.
