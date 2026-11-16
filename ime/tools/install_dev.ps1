<#
.SYNOPSIS  开发用:把 target\debug 里的探针 DLL 部署到 C:\Program Files\TypeInput\ 并重新登记 COM 类。
.DESCRIPTION
  必须以管理员身份运行(写 Program Files 和 HKLM)。
  每次用不同的 -Name:D2R 等进程加载过的 DLL 不会卸载,覆盖同名文件会失败;换名后新进程用新文件。
  这是开发辅助脚本,不是安装器(P5 才做真正的安装/卸载)。
  撤销:C:\Program Files\TypeInput\tsfctl.exe uninstall --machine
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File ime\tools\install_dev.ps1 -Name probe_tip_r4.dll
#>
param([Parameter(Mandatory)][string]$Name)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$build = Join-Path $PSScriptRoot '..\target\debug'
$dst = 'C:\Program Files\TypeInput'
New-Item -ItemType Directory -Force -Path $dst | Out-Null
Copy-Item (Join-Path $build 'probe_tip.dll') (Join-Path $dst $Name) -Force
Copy-Item (Join-Path $build 'tsfctl.exe') (Join-Path $dst 'tsfctl.exe') -Force
& (Join-Path $dst 'tsfctl.exe') install (Join-Path $dst $Name) --machine
if ($LASTEXITCODE -ne 0) { throw "tsfctl install 失败,退出码 $LASTEXITCODE" }
"完成: $dst\$Name 已登记。"
