$ErrorActionPreference = 'Stop'

$repoSlug = 'jjun504/agy-mini-pet'
$releaseBase = "https://github.com/$repoSlug/releases/latest/download"
$rawBase = "https://raw.githubusercontent.com/$repoSlug/main"

$scriptPath = $MyInvocation.MyCommand.Path
$repoRoot = if ($scriptPath) { Split-Path -Parent $scriptPath } else { $null }
$hasLocalRepo = $repoRoot -and (Test-Path (Join-Path $repoRoot 'Cargo.toml'))

$pluginDir = Join-Path $env:USERPROFILE '.gemini\config\plugins\agy-mini-pet'
$binDir = Join-Path $pluginDir 'bin'
$assetsDir = Join-Path $pluginDir 'assets'
$sidecarDir = Join-Path $pluginDir 'sidecars\agy_mini_pet'

New-Item -ItemType Directory -Force -Path $binDir, $assetsDir, $sidecarDir | Out-Null

if ($hasLocalRepo -and (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Push-Location $repoRoot
    try {
        cargo build --release
    } finally {
        Pop-Location
    }
    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repoRoot 'target' }
    $releaseDir = Join-Path $targetDir 'release'
    Get-Process agy-mini-pet -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 300
    Copy-Item (Join-Path $releaseDir 'agy-mini-pet.exe') (Join-Path $binDir 'agy-mini-pet.exe') -Force
    Copy-Item (Join-Path $releaseDir 'agy-mini-pet-hook.exe') (Join-Path $binDir 'agy-mini-pet-hook.exe') -Force
    $localLogo = Join-Path $repoRoot 'assets\logo.jpg'
    if (Test-Path $localLogo) {
        Copy-Item $localLogo (Join-Path $assetsDir 'logo.jpg') -Force
    }
} else {
    Get-Process agy-mini-pet -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 300
    Write-Host "Downloading prebuilt binaries from GitHub Releases ($repoSlug)..."
    Invoke-WebRequest -UseBasicParsing -Uri "$releaseBase/agy-mini-pet.exe" -OutFile (Join-Path $binDir 'agy-mini-pet.exe')
    Invoke-WebRequest -UseBasicParsing -Uri "$releaseBase/agy-mini-pet-hook.exe" -OutFile (Join-Path $binDir 'agy-mini-pet-hook.exe')
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$rawBase/assets/logo.jpg" -OutFile (Join-Path $assetsDir 'logo.jpg')
    } catch {
        # Logo is optional for runtime
    }
}

$petExeEscaped = (Join-Path $binDir 'agy-mini-pet.exe').Replace('\', '\\')
$hookExeEscaped = (Join-Path $binDir 'agy-mini-pet-hook.exe').Replace('\', '\\')
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)

$pluginJson = @'
{
  "name": "agy-mini-pet",
  "displayName": "Antigravity Mini Pet",
  "version": "0.1.0",
  "description": "\u8f7b\u91cf\u7ea7 Antigravity \u684c\u9762\u5ba0\u7269\u63d2\u4ef6\uff0c\u517c\u5bb9 Codex \u5ba0\u7269\u5305\uff08pet.json + spritesheet.webp\uff09\u5e76\u5b9e\u65f6\u54cd\u5e94\u4f1a\u8bdd\u72b6\u6001\u3002",
  "logo": "assets/logo.jpg",
  "homepage": "https://github.com/jjun504/agy-mini-pet",
  "repository": "https://github.com/jjun504/agy-mini-pet",
  "license": "MIT"
}
'@
[System.IO.File]::WriteAllText((Join-Path $pluginDir 'plugin.json'), $pluginJson, $utf8NoBom)

$hooksJson = @"
{
  "agy-mini-pet": {
    "SessionStart": [
      {
        "type": "command",
        "command": "\"$hookExeEscaped\" session.start",
        "timeout": 2
      }
    ],
    "PostInvocation": [
      {
        "type": "command",
        "command": "\"$hookExeEscaped\" user.prompt",
        "timeout": 2
      }
    ],
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "\"$hookExeEscaped\" tool.before",
            "timeout": 2
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "\"$hookExeEscaped\" tool.after",
            "timeout": 2
          }
        ]
      }
    ],
    "PostToolUseFailure": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "\"$hookExeEscaped\" posttoolusefailure",
            "timeout": 2
          }
        ]
      }
    ],
    "Stop": [
      {
        "type": "command",
        "command": "\"$hookExeEscaped\" session.stop",
        "timeout": 2
      }
    ]
  }
}
"@
[System.IO.File]::WriteAllText((Join-Path $pluginDir 'hooks.json'), $hooksJson, $utf8NoBom)

$sidecarJson = @"
{
  "command": "$petExeEscaped",
  "args": [
    "sidecar"
  ],
  "description": "Antigravity Mini Pet \u684c\u9762\u5ba0\u7269\u914d\u7f6e\u4fa7\u680f\u4e0e\u5b9e\u65f6\u63a7\u5236\u4e2d\u5fc3",
  "display_name": "Antigravity Mini Pet",
  "has_web_ui": true,
  "restart_policy": "always",
  "ui_config": {
    "display_name": "Antigravity Mini Pet",
    "views": [
      {
        "entrypoint": "SIDECAR_UI_ENTRYPOINT_AUX_PANE",
        "path": "/",
        "title": "Antigravity Mini Pet"
      }
    ]
  }
}
"@
[System.IO.File]::WriteAllText((Join-Path $sidecarDir 'sidecar.json'), $sidecarJson, $utf8NoBom)

if (Get-Command agy -ErrorAction SilentlyContinue) {
    agy plugin enable agy-mini-pet | Out-Null
}

Write-Host "Installed agy-mini-pet to $pluginDir"
