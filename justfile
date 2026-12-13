# Drive-backed development. One-time setup: copy .env.example to .env, point it at the service-account key, run `just drive-auth`.
# Pick the Drive copy with `just env=production render`; the default is development.

set dotenv-load

set windows-shell := ["powershell.exe", "-NoProfile", "-Command"]

env := "development"
# SSH destination of the board; set BOARD in .env.
board := env_var_or_default("BOARD", "root@orange-you-glad")
board_target := env_var_or_default("OYG_BOARD_TARGET_DIR", "C:/t/oyg")
# Drive folder IDs under "Orange You Glad".
folder := if env == "production" { "1foxxmTR49YCuahiHT8zbkNTgLo2DIKOS" } else if env == "development" { "1Ft5AAQ4Upz8UzcSyc2xIb1gThZaXgl_L" } else { error("env must be production or development") }
photos := "scratch/photos/" + env
config := "config." + env + ".local.toml"
export OYG_LIBRARY := replace(justfile_directory(), "\\", "/") + "/" + photos
root := replace(justfile_directory(), "\\", "/")

default:
    @just --list

# fmt, clippy and tests, as in CI
check:
    cargo fmt --all --check
    cargo clippy --all-targets -- -D warnings
    cargo test

# One-time: create the rclone `gdrive` remote from the service-account key named in .env (no browser).
drive-auth:
    rclone config create gdrive drive service_account_file=$env:GDRIVE_SERVICE_ACCOUNT_FILE scope=drive.readonly

# Mirror Processed/ and Config/ of the Drive env into scratch/photos/<env>; rclone deletes anything else there.
sync:
    rclone sync "gdrive,root_folder_id={{folder}}:" {{photos}} --ignore-case --include "/Processed/*.{jpg,jpeg,png,webp}" --include "/Config/*.{json,toml}" --max-size 25M --max-delete 50 --drive-skip-gdocs --transfers 2

# Point a git-ignored config at the synced folder.
config:
    @echo 'library_root = "{{root}}/{{photos}}"' | Out-File -Encoding ascii {{config}}

# Sync, then render one collage to out.png (no TV needed).
render: sync config
    cargo run --release -- --config {{config}} --output out.png --once

# Sync, then keep running, rewriting out.png each cycle.
run: sync config
    cargo run --release -- --config {{config}} --output out.png

# Sync, then keep running in a desktop window (Esc or close to quit).
window: sync config
    cargo run --release --features window -- --config {{config}} --window

# Build the board's static binary on this computer and install it over SSH (config is untouched).
deploy:
    $env:CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "rust-lld"; cargo build --release --locked --target aarch64-unknown-linux-musl --target-dir {{board_target}}
    scp {{board_target}}/aarch64-unknown-linux-musl/release/orange-you-glad {{board}}:/tmp/orange-you-glad.new
    ssh {{board}} "install -m 0755 /tmp/orange-you-glad.new /usr/local/bin/orange-you-glad && rm /tmp/orange-you-glad.new"

# Watch the board's own output in a browser at http://localhost:8080 (Ctrl+C stops it).
board-live interval="15":
    ssh -t -o ExitOnForwardFailure=yes -L 8080:127.0.0.1:8080 {{board}} "runuser -u orange-you-glad -- orange-you-glad --live 127.0.0.1:8080 --size 960x540 --interval {{interval}}"

# Window preview of a generated library (60 mixed-shape pictures), no Drive needed.
window-sample:
    cargo run --example sample_library -- scratch/photos/sample
    @echo 'library_root = "{{root}}/scratch/photos/sample"' | Out-File -Encoding ascii config.sample.local.toml
    cargo run --release --features window -- --config config.sample.local.toml --window

# Sync the development Drive copy, then run the ignored tests in tests/drive_integration.rs.
integration: sync
    cargo test --test drive_integration -- --ignored

# Generate the shape pictures into scratch/drive-upload to copy into the Drive development folder (Processed/*, and merge Config/subjects.json into the existing one).
sample-for-drive:
    cargo run --example sample_library -- scratch/drive-upload

# One-time: create the write-scoped rclone remote `gdrive-rw` (Editor service account) used by scripts/intake.ps1.
drive-auth-writer:
    rclone config create gdrive-rw drive service_account_file=$env:GDRIVE_WRITER_SERVICE_ACCOUNT_FILE scope=drive
