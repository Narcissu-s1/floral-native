<#
花笺验收工具 · PowerShell 包装入口
====================================
PowerShell 转发参数，Python 处理中文参数和输出。原版程序默认从 target\original\floral-notepaper.exe 读取。

用法示例：
  powershell -NoProfile -ExecutionPolicy Bypass -File qa\run_qa.ps1 selftest
  powershell -NoProfile -ExecutionPolicy Bypass -File qa\run_qa.ps1 orig --root qa\runs\orig_empty --library empty --duration 120
  powershell -NoProfile -ExecutionPolicy Bypass -File qa\run_qa.ps1 new  --root qa\runs\new_k1 --library k1 --duration 60 --snap-at 15,30
  powershell -NoProfile -ExecutionPolicy Bypass -File qa\run_qa.ps1 matrix --which orig --root qa\runs\orig_matrix
  powershell -NoProfile -ExecutionPolicy Bypass -File qa\run_qa.ps1 matrix --which new  --root qa\runs\new_matrix
  powershell -NoProfile -ExecutionPolicy Bypass -File qa\run_qa.ps1 prepare --root qa\runs\demo --library stress
#>
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$QaArgs
)

$ErrorActionPreference = "Stop"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path

# 优先使用 python，其次 py；两者都没有时给出明确提示
$python = $null
if (Get-Command python -ErrorAction SilentlyContinue) {
    $python = "python"
} elseif (Get-Command py -ErrorAction SilentlyContinue) {
    $python = "py"
}
if (-not $python) {
    Write-Error "未找到 Python（python/py），无法运行花笺验收工具。"
    exit 2
}

$cli = Join-Path $scriptDir "qa_cli.py"
if (-not (Test-Path $cli)) {
    Write-Error "未找到 $cli"
    exit 2
}

# 让 Python 输出使用 UTF-8，避免中文乱码
$env:PYTHONIOENCODING = "utf-8"
$env:PYTHONUTF8 = "1"

if (-not $QaArgs -or $QaArgs.Count -eq 0) {
    & $python $cli --help
    exit $LASTEXITCODE
}

& $python $cli @QaArgs
exit $LASTEXITCODE
