<#
.SYNOPSIS  开发用:部署 P1 的 TypeInput(tip.dll + server.exe)到 C:\Program Files\TypeInput\ 并登记。
.DESCRIPTION
  必须以管理员身份运行。每次用不同的 -Name(如 tip_r1.dll):被应用加载过的 DLL 不会卸载,覆盖同名文件会失败。
  做的事:停掉所有账户里正在运行的 typeinput-server → 复制文件 → tsfctl 登记 TIP(--tip=main)
          → 写 HKLM Run 自启项(每个账户登录时拉起自己的 server)。
  撤销:C:\Program Files\TypeInput\tsfctl.exe uninstall --machine --tip=main ,并删除 HKLM Run 里的 TypeInputServer。
  这是开发辅助脚本,不是安装器(P5 才做真正的安装/卸载)。
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File ime\tools\install_tip.ps1 -Name tip_r1.dll
  powershell -ExecutionPolicy Bypass -File ime\tools\install_tip.ps1 -Name tip_r1.dll -Build release -Autostart
#>
param([Parameter(Mandatory)][string]$Name, [switch]$Autostart, [ValidateSet('debug', 'release')][string]$Build = 'debug')
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$src = Join-Path $PSScriptRoot "..\target\$Build"
$dst = 'C:\Program Files\TypeInput'
New-Item -ItemType Directory -Force -Path $dst | Out-Null

# server 在运行时 exe 被占用,先停(所有账户的实例;管理员才能停别人的进程)
Get-Process -Name 'typeinput-server' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

Copy-Item (Join-Path $src 'typeinput_tip.dll') (Join-Path $dst $Name) -Force
Copy-Item (Join-Path $src 'typeinput-server.exe') (Join-Path $dst 'typeinput-server.exe') -Force
Copy-Item (Join-Path $src 'typeinput-settings.exe') (Join-Path $dst 'typeinput-settings.exe') -Force
Copy-Item (Join-Path $src 'tsfctl.exe') (Join-Path $dst 'tsfctl.exe') -Force
& (Join-Path $dst 'tsfctl.exe') install (Join-Path $dst $Name) --machine --tip=main
if ($LASTEXITCODE -ne 0) { throw "tsfctl install 失败,退出码 $LASTEXITCODE" }

if ($Autostart) {
    $run = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
    Set-ItemProperty -Path $run -Name 'TypeInputServer' -Value ('"' + (Join-Path $dst 'typeinput-server.exe') + '"')
    "完成: $dst\$Name 已登记;server 自启项已写入 HKLM Run(所有账户登录时启动)。"
} else {
    "完成: $dst\$Name 已登记。未写自启项:server 由 tip 在需要时拉起(加 -Autostart 才写 HKLM Run)。"
}
