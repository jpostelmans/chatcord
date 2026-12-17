# One command to ship: tests -> bundle -> push to GitHub -> update the Proxmox container -> wait until it's done.
#   .\deploy.ps1 -Message "what changed"        everything
#   .\deploy.ps1 -SkipTests                      skip cargo test + smoke test
#   .\deploy.ps1 -NoPush / -NoDeploy / -NoExe   leave a part out
# Desktop exe: raise "version" in client-tauri\Cargo.toml and run this. A version with no GitHub release yet gets built, signed and published (needs `gh auth login` once); installed apps update themselves.
# Needs: git, OpenSSH (ssh/scp, built into Windows), tar, and for the tests cargo + node. First run asks once for your GitHub login and once for the Proxmox root password (then an ssh key is installed).
param(
  [string]$Message = "",
  [switch]$SkipTests, [switch]$NoPush, [switch]$NoDeploy, [switch]$NoExe,
  [string]$Server = "root@192.168.0.102", [int]$CT = 113,
  [string]$Repo = "https://github.com/jpostelmans/chatcord.git",
  [string]$Site = "https://chat.jordypostelmans.com/"
)
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot
function Quiet([scriptblock]$sb) { $e = $ErrorActionPreference; $ErrorActionPreference = "Continue"; & $sb 2>$null | Out-Null; $ErrorActionPreference = $e; $LASTEXITCODE -eq 0 }
function Must([string]$what) { if ($LASTEXITCODE) { throw "$what failed (exit $LASTEXITCODE)" } }

# 1. tests
if (-not $SkipTests) { powershell -NoProfile -ExecutionPolicy Bypass -File tests\run.ps1; Must "tests" }

# 2. bundle (the .sh files must have unix line endings or bash on the server chokes)
foreach ($f in Get-ChildItem deploy -Filter *.sh) {
  $t = [IO.File]::ReadAllText($f.FullName); if ($t.Contains("`r")) { [IO.File]::WriteAllText($f.FullName, $t.Replace("`r`n", "`n"), (New-Object Text.UTF8Encoding $false)) }
}
tar -czf deploy\chatcord-src.tar.gz Cargo.toml Cargo.lock src; Must "tar"

# 3. GitHub
if (-not $NoPush) {
  if (-not (Test-Path .git)) { # first time: adopt whatever is already on GitHub instead of fighting it
    git init -q -b main; Must "git init"
    git config core.safecrlf false # silences the harmless "LF will be replaced by CRLF" notes
    git remote add origin $Repo
    if (Quiet { git ls-remote --exit-code origin main }) {
      git fetch -q origin; Must "git fetch"
      git reset -q origin/main; Must "git reset"
      git ls-files --deleted | ForEach-Object { git checkout -- $_ } # files that only exist on GitHub (README...) stay
    }
  }
  if (-not (Test-Path .gitignore)) {
    "target/`nnode_modules/`n*.db`n*.db-*`nbackups/`ncert.pem`ncert.names`nkey.pem`n*.key`nrelease-out*/`ndeploy/chatcord-src.tar.gz`n" | Set-Content .gitignore -Encoding ascii
  }
  if (-not (Test-Path .gitattributes)) { "*.sh text eol=lf`n" | Set-Content .gitattributes -Encoding ascii }
  if (-not (git config user.name)) { git config user.name "jpostelmans" }
  if (-not (git config user.email)) { git config user.email "jpostelmans@users.noreply.github.com" }
  git add -A; Must "git add"
  $bad = git diff --cached --name-only | Where-Object { $_ -match '\.db(-.*)?$|key\.pem$|cert\.pem$|\.key$|\.env$' }
  if ($bad) { git reset -q; throw "Refusing to push secrets/data: $($bad -join ', ')" }
  if (git status --porcelain) { git commit -q -m $(if ($Message) { $Message } else { "Deploy " + (Get-Date -Format "yyyy-MM-dd HH:mm") }); Must "git commit" }
  git push origin HEAD:main; Must "git push"
  Write-Host "Pushed to $Repo" -ForegroundColor Green
}

# 3b. desktop exe: a version number in client-tauri\Cargo.toml without a GitHub release yet = build it, sign it, publish it
if (-not $NoPush -and -not $NoExe) {
  $ver = (Select-String -Path client-tauri\Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
  $slug = $Repo -replace '^https://github.com/', '' -replace '\.git$', ''
  if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { Write-Warning "GitHub CLI (gh) not installed, so the exe release check is skipped. Install: winget install --id GitHub.cli -e, then: gh auth login" }
  elseif (Quiet { gh release view "v$ver" --repo $slug }) { Write-Host "Desktop exe v$ver is already released." }
  else {
    Write-Host "Building desktop exe v$ver (first time takes a few minutes)..." -ForegroundColor Cyan
    Push-Location client-tauri; try { cargo build --release; Must "exe build" } finally { Pop-Location }
    $exe = Join-Path ($(if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "client-tauri\target" })) "release\chatcord-client.exe"
    $out = "client-tauri\release-out"; Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
    node client-tauri\release.mjs sign $exe $out; Must "signing (run: node client-tauri\release.mjs keygen once, if you have no key)"
    gh release create "v$ver" "$out\Chatcord.exe" "$out\latest.json" --repo $slug --target main --title "v$ver" --notes $(if ($Message) { $Message } else { "Desktop client v$ver" }); Must "gh release create"
    Write-Host "Published desktop exe v$ver" -ForegroundColor Green
  }
}

# 4. Proxmox container
if (-not $NoDeploy) {
  $o = "-o", "StrictHostKeyChecking=accept-new", "-o", "BatchMode=yes"
  if (-not (Quiet { ssh @o $Server true })) { # no key installed yet: do it once (asks for the root password)
    $key = "$env:USERPROFILE\.ssh\id_ed25519"
    if (-not (Test-Path $key)) { New-Item -ItemType Directory -Force "$env:USERPROFILE\.ssh" | Out-Null; ssh-keygen -t ed25519 -N '""' -f $key -q; Must "ssh-keygen" }
    Write-Host "Installing an ssh key on $Server (enter its password once)..."
    Get-Content "$key.pub" | ssh -o StrictHostKeyChecking=accept-new $Server "mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys"; Must "ssh key install"
  }
  ssh @o $Server "mkdir -p /root/chatcord-deploy && pct exec $CT -- rm -f /root/update.log"; Must "ssh"
  scp @o @((Get-ChildItem deploy -File).FullName) "${Server}:/root/chatcord-deploy/"; Must "scp"
  ssh @o $Server "bash /root/chatcord-deploy/proxmox-update.sh $CT"; Must "starting the update"
  Write-Host "Rebuilding on the server (takes a few minutes)" -NoNewline
  $done = $false
  for ($i = 0; $i -lt 120 -and -not $done; $i++) { # up to 20 minutes
    Start-Sleep 10; Write-Host "." -NoNewline
    $r = @(ssh @o $Server "pct exec $CT -- tail -n 4 /root/update.log 2>/dev/null; systemctl is-active chatcord-update")
    if ($r -match "UPDATE DONE") { $done = $true; Write-Host ""; Write-Host ($r -match "UPDATE DONE" | Select-Object -First 1) -ForegroundColor Green }
    elseif ($r[-1] -ne "active" -and $i -gt 1) { Write-Host ""; $r | Write-Host; throw "The update stopped without finishing. Full log: ssh $Server 'pct exec $CT -- cat /root/update.log'" }
  }
  if (-not $done) { throw "Still not finished after 20 minutes. Check: ssh $Server 'pct exec $CT -- tail -n 30 /root/update.log'" }
  try { Write-Host "Site answers: HTTP $((Invoke-WebRequest $Site -UseBasicParsing -TimeoutSec 20).StatusCode)" -ForegroundColor Green } catch { Write-Warning "Updated, but $Site didn't answer yet: $($_.Exception.Message)" }
}
