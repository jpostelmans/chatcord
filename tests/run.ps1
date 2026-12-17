# Runs every automated check: Rust unit tests, then the server smoke test against a throwaway server (own temp database, nothing of yours is touched).
Set-Location (Split-Path $PSScriptRoot)
cargo test; if ($LASTEXITCODE) { throw "cargo test failed" }
cargo build; if ($LASTEXITCODE) { throw "cargo build failed" }
$exe = Join-Path ($(if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "target" })) "debug\chatcord.exe"
$tmp = Join-Path $env:TEMP ("cc-smoke-" + [guid]::NewGuid().ToString("N").Substring(0, 8)); New-Item -ItemType Directory $tmp | Out-Null
$env:CHATCORD_DB = Join-Path $tmp "t.db"; $env:CHATCORD_BACKUP_DIR = Join-Path $tmp "backups"; $env:CHATCORD_PAGE = "5"; $env:CHATCORD_PORT = "3100"
$srv = Start-Process $exe -WorkingDirectory $tmp -PassThru -WindowStyle Hidden
try { Start-Sleep 3; node --experimental-websocket tests/smoke.mjs http://localhost:3100; if ($LASTEXITCODE) { throw "smoke test failed" } }
finally { Stop-Process -Id $srv.Id -Force -ErrorAction SilentlyContinue; Start-Sleep 1; Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue; Remove-Item Env:CHATCORD_DB, Env:CHATCORD_BACKUP_DIR, Env:CHATCORD_PAGE, Env:CHATCORD_PORT }
