# Installs the last Electron version, upgrades it to the Rust installer, starts it, uninstalls it
# and installs it once more on a clean account. Only for GitHub's throwaway machines: it starts
# installers and a release build, which uses the real %APPDATA%\Farscreen and listens on the network.
param(
  [Parameter(Mandatory)] [string] $Old,
  [Parameter(Mandatory)] [string] $New,
  [Parameter(Mandatory)] [string] $Version,
  [string] $Logs = 'out/release-rust-logs'
)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true') { throw 'Only for GitHub Actions: this installs and starts Farscreen.' }

$folder = Join-Path $env:LOCALAPPDATA 'Programs\farscreen'
$exe = Join-Path $folder 'Farscreen.exe'
$data = Join-Path $env:APPDATA 'Farscreen'
$settings = Join-Path $data 'farscreen.json'
$state = Join-Path $data 'Local State'
$log = Join-Path $data 'logs\farscreen.log'
$entry = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\597c7842-3f17-5941-8eee-2649de727d08'
New-Item -ItemType Directory -Force $Logs | Out-Null

function Wait-Until([string] $what, [int] $seconds, [scriptblock] $done) {
  $end = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $end) {
    if (& $done) { Write-Host "ok: $what"; return }
    Start-Sleep -Milliseconds 500
  }
  throw "after $seconds s, still not: $what"
}
function Assert-That([string] $what, $condition) {
  if (-not $condition) { throw "not true: $what" }
  Write-Host "ok: $what"
}
function Get-Farscreen { @(Get-Process Farscreen -ErrorAction SilentlyContinue) }
function Invoke-Installer([string] $file, [string[]] $arguments) {
  $p = Start-Process $file -ArgumentList $arguments -PassThru
  if (-not $p.WaitForExit(180000)) { throw "$file did not end" }
  Assert-That "$(Split-Path $file -Leaf) $arguments ended with 0, not $($p.ExitCode)" ($p.ExitCode -eq 0)
}
function Test-Page {
  try { (Invoke-WebRequest 'http://127.0.0.1:4747/' -UseBasicParsing -TimeoutSec 3).StatusCode -eq 200 } catch { $false }
}
function Save-Screen([string] $name) {
  try {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $image = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    [System.Drawing.Graphics]::FromImage($image).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
    $image.Save((Join-Path (Resolve-Path $Logs) "$name.png"))
  } catch { Write-Host "no picture of the screen: $_" }
}
function Test-Rust([string] $name, [string[]] $arguments, [int] $seconds) {
  if (Test-Path $log) { Remove-Item $log }
  $p = Start-Process $exe -ArgumentList $arguments -PassThru
  Wait-Until "$name serves its page" 60 { Test-Page }
  Start-Sleep -Seconds $seconds
  Save-Screen $name
  Assert-That "$name still runs after $seconds s" (-not $p.HasExited)
  $views = @(Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe'" | Where-Object { $_.CommandLine -like '*Farscreen*' }).Count
  Write-Host "$name has $views WebView2 processes"
  if ($arguments -contains '--show-panel') { Assert-That 'the panel is shown by WebView2' ($views -gt 0) }
  # WM_CLOSE, as Windows and the installer send it.
  taskkill /PID $p.Id | Out-Host
  Wait-Until "$name ended" 20 { $p.HasExited }
  Copy-Item $log (Join-Path $Logs "$name.log")
  $text = Get-Content $log -Raw
  Write-Host $text
  Assert-That "$name shut down in order" ($text -match 'shut down')
  Assert-That "$name did not panic" ($text -notmatch 'panick')
}
function Assert-Installed {
  $files = @(Get-ChildItem $folder -Recurse -File | ForEach-Object { $_.FullName.Substring($folder.Length + 1) } | Sort-Object)
  Write-Host ($files -join ', ')
  foreach ($f in 'Farscreen.exe', 'WebView2Loader.dll', 'LICENSE.txt', 'THIRD_PARTY_NOTICES.md', 'Uninstall Farscreen.exe') {
    Assert-That "$f is installed" ($files -contains $f)
  }
  Assert-That 'no Electron files are left' (-not ($files | Where-Object { $_ -match 'asar|\.pak$|ffmpeg\.dll|icudtl' }))
  Assert-That "the program is $Version" ((Get-Item $exe).VersionInfo.ProductVersion -eq $Version)
  Assert-That "Windows lists $Version" ((Get-ItemProperty $entry).DisplayVersion -eq $Version)
}

Assert-That 'no Farscreen before' (-not (Test-Path $exe))

Write-Host '== The Electron version'
Invoke-Installer $Old @('/S')
Start-Process $exe -ArgumentList '--hidden'
Wait-Until 'the Electron version serves its page' 90 { Test-Page }
Wait-Until 'it wrote its settings' 30 { Test-Path $settings }
# Chromium writes the key of the stored secrets some seconds later.
Wait-Until 'it wrote the key of its secrets' 60 { (Test-Path $state) -and (Get-Content $state -Raw) -match 'encrypted_key' }
Get-Farscreen | Stop-Process -Force
Wait-Until 'it ended' 20 { (Get-Farscreen).Count -eq 0 }
$before = Get-Content $settings -Raw | ConvertFrom-Json
$secrets = $before.credentials | ConvertTo-Json -Compress
Assert-That 'it stored a secret, the pairing of the phone remote' ($secrets -match 'pairing')
$before.settings | Add-Member -Force NoteProperty deviceName 'Upgrade test'
$before.settings | Add-Member -Force NoteProperty theme 'dark'
[IO.File]::WriteAllText($settings, ($before | ConvertTo-Json -Depth 20))

Write-Host '== The upgrade, while the old version runs'
Start-Process $exe -ArgumentList '--hidden'
Wait-Until 'the Electron version runs again' 90 { Test-Page }
Invoke-Installer $New @('--updated', '/S')
Wait-Until 'the old version ended' 20 { (Get-Farscreen).Count -eq 0 }
Assert-Installed
Test-Rust 'after-upgrade' @('--hidden') 65
$file = Get-Content $settings -Raw | ConvertFrom-Json
$after = $file.settings
Assert-That 'the stored secrets could be read' ((Get-Content (Join-Path $Logs 'after-upgrade.log') -Raw) -notmatch 'cannot be read|made a new key')
Assert-That 'the stored secrets were kept' (($file.credentials | ConvertTo-Json -Compress) -eq $secrets)
Assert-That 'the device name was kept' ($after.deviceName -eq 'Upgrade test')
Assert-That 'the theme was kept' ($after.theme -eq 'dark')
Test-Rust 'panel' @('--show-panel') 15

Write-Host '== Uninstall, then a first install'
Invoke-Installer (Join-Path $folder 'Uninstall Farscreen.exe') @('/S')
Wait-Until 'the program is gone' 60 { -not (Test-Path $exe) }
if (Test-Path $data) { Remove-Item -Recurse -Force $data }
Invoke-Installer $New @('/S')
Assert-Installed
Get-Farscreen | Stop-Process -Force
Test-Rust 'first-start' @() 15
Write-Host 'The upgrade, the panel and a first install work.'
