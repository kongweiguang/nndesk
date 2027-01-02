# @author kongweiguang

<#
.SYNOPSIS
    NNDesk Windows 管理员安装程序冒烟测试（静默安装 -> HKLM 校验 -> 覆盖重装 -> 干净卸载）。
.DESCRIPTION
    验证系统级管理员安装器（PrivilegesRequired=admin）在含空格目录下的静默安装、HKLM 卸载注册表写入、
    可执行版本输出、静默覆盖重装与干净卸载闭环。默认传入 /SKIPDRIVERSETUP 避免冒烟过程污染宿主机 PnP 驱动库，
    需要连带实测驱动安装时可显式传入 -RunDriverSetup。
    -VerifySilentDefaults 不传任何驱动开关，通过首次安装与覆盖重装的 Inno Exec 日志验证静默默认延后驱动安装；
    可搭配 -ExpectBundledVdd 要求离线 INF 载荷落地，并检查原本无托管标记时安装不会创建标记。
    测试前无托管 VDD 标记时，卸载器不传 /SKIPDRIVERSETUP 以覆盖真实静默卸载路径；
    若测试前已存在托管 VDD 标记，卸载显式追加 /SKIPDRIVERSETUP 并输出日志以保护宿主机预存托管驱动。
    与 -RunDriverSetup 互斥。
#>

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Installer,
    [Parameter(Mandatory = $true)]
    [string]$ExpectedVersion,
    [switch]$RunDriverSetup,
    [switch]$VerifySilentDefaults,
    [switch]$ExpectBundledVdd,
    [switch]$RunHostServiceSetup
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ($VerifySilentDefaults -and $RunDriverSetup) {
    throw '-VerifySilentDefaults and -RunDriverSetup are mutually exclusive; choose exactly one driver setup mode.'
}

# 校验当前 PowerShell 进程是否具备 Windows 管理员权限（静默执行 PrivilegesRequired=admin 安装器所必需）。
function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# 在隐藏窗口下同步执行子进程并校验退出码为 0。
function Invoke-HiddenProcess {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$ArgumentList
    )
    $process = Start-Process -FilePath $FilePath -ArgumentList $ArgumentList `
        -Wait -PassThru -WindowStyle Hidden
    if ($process.ExitCode -ne 0) {
        throw "Process failed with exit code $($process.ExitCode): $FilePath"
    }
}

# Inno 6.7.1 将 [Run] 执行记录拆为 Running Exec filename/parameters 两行，旧版使用 Exec: 单行；
# 只匹配带时间戳的实际执行参数，Setup command line、[Run] 配置、注释和状态文本均不计数。
# 同时按需检查离线 INF 载荷，以及原本无标记时不得创建托管标记。
function Assert-SilentInstallDefaults {
    param(
        [Parameter(Mandatory = $true)][string]$LogPath,
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$ManagedVddMarkerPath,
        [bool]$HadManagedVddMarker,
        [Parameter(Mandatory = $true)][string]$Phase,
        [switch]$ExpectBundledVdd
    )
    if (-not (Test-Path -LiteralPath $LogPath -PathType Leaf)) {
        throw "Inno log is missing after ${Phase}: $LogPath"
    }
    $driverExecutions = @(Get-Content -LiteralPath $LogPath | Where-Object {
        $_ -match '^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3}\s+(?:Running Exec parameters:|Exec:)\s' -and
        (($_ -match '--setup-vdd(?=\s|"|$)') -or ($_ -match '--setup-steam-audio(?=\s|"|$)'))
    })
    if ($driverExecutions.Count -gt 0) {
        throw "Silent $Phase executed optional driver setup:`n$($driverExecutions -join "`n")"
    }

    if ($ExpectBundledVdd) {
        $vddDriverDir = Join-Path $InstallDir 'drivers\vdd'
        $infFiles = @(Get-ChildItem -LiteralPath $vddDriverDir -Filter '*.inf' -File -Recurse -ErrorAction SilentlyContinue)
        if ($infFiles.Count -eq 0) {
            throw "Expected at least one bundled VDD INF under ${vddDriverDir} after $Phase"
        }
    }
    if ((-not $HadManagedVddMarker) -and (Test-Path -LiteralPath $ManagedVddMarkerPath)) {
        throw "Silent $Phase created the managed VDD marker although it was absent before installation: $ManagedVddMarkerPath"
    }
}

if (-not (Test-IsAdministrator)) {
    throw 'smoke-windows-installer.ps1 must run in an elevated Administrator shell because nndesk.iss uses PrivilegesRequired=admin'
}

$installerPath = [IO.Path]::GetFullPath($Installer)
if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf)) {
    throw "Installer does not exist: $installerPath"
}
if ($ExpectedVersion -notmatch '^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$') {
    throw 'ExpectedVersion must be exact SemVer'
}

$machineUninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1'
$legacyUserUninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1'

if (Test-Path -LiteralPath $machineUninstallKey) {
    throw "Refusing to run destructive installer smoke while an existing nnDesk machine installation is registered at $machineUninstallKey"
}

$root = Join-Path ([IO.Path]::GetTempPath()) ("nndesk-installer-smoke-" + [guid]::NewGuid().ToString('N'))
# 刻意使用含空格的安装目录名，确保 Inno /DIR 参数转义在含空格系统目录下可靠生效。
$installDir = Join-Path $root 'install dir'
$installLog = Join-Path $root 'installer log.txt'
$managedVddMarkerPath = 'C:\VirtualDisplayDriver\.nndesk-managed-vdd.json'
$hadManagedVddMarker = $false
if ($VerifySilentDefaults) {
    # 必须在首次安装前记录主机状态，只有原本无标记时才断言安装不会擅自创建标记。
    $hadManagedVddMarker = Test-Path -LiteralPath $managedVddMarkerPath
}

try {
    New-Item -ItemType Directory -Path $root | Out-Null
    $installArguments = @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/CLOSEAPPLICATIONS',
        "/DIR=""$installDir"""
    )
    if ($VerifySilentDefaults) {
        # Inno /LOG 使用双引号包裹路径，PowerShell 以双双引号转义，确保含空格的临时日志路径仍是单一参数。
        $installArguments += "/LOG=""$installLog"""
    }
    if ($RunDriverSetup) {
        $installArguments += '/RUNDRIVERSETUP'
    }
    elseif (-not $VerifySilentDefaults) {
        $installArguments += '/SKIPDRIVERSETUP'
    }
    if (-not $RunHostServiceSetup) {
        $installArguments += '/SKIPHOSTSERVICE'
    }

    if ($VerifySilentDefaults -and (Test-Path -LiteralPath $installLog)) {
        Remove-Item -LiteralPath $installLog -Force
    }
    Invoke-HiddenProcess -FilePath $installerPath -ArgumentList $installArguments
    if ($VerifySilentDefaults) {
        Assert-SilentInstallDefaults -LogPath $installLog -InstallDir $installDir `
            -ManagedVddMarkerPath $managedVddMarkerPath -HadManagedVddMarker $hadManagedVddMarker `
            -Phase 'initial install' -ExpectBundledVdd:$ExpectBundledVdd
    }

    $executable = Join-Path $installDir 'nnDesk.exe'
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'nndesk-update-helper.exe', 'LICENSE.txt', 'README.md', 'unins000.exe')) {
        $path = Join-Path $installDir $relative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Installed payload is missing: $relative"
        }
    }

    if (-not (Test-Path -LiteralPath $machineUninstallKey)) {
        throw "Expected HKLM Inno uninstall registry key is missing: $machineUninstallKey"
    }
    if (Test-Path -LiteralPath $legacyUserUninstallKey) {
        throw "Admin installer unexpectedly left legacy HKCU uninstall registry key behind: $legacyUserUninstallKey"
    }

    $regProps = Get-ItemProperty -LiteralPath $machineUninstallKey
    $registeredDir = ([string]$regProps.InstallLocation).TrimEnd('\')
    if ($registeredDir -ne $installDir.TrimEnd('\')) {
        throw "Registered HKLM InstallLocation mismatch: actual='$registeredDir', expected='$installDir'"
    }
    if ([string]$regProps.DisplayVersion -ne $ExpectedVersion) {
        throw "Registered HKLM DisplayVersion mismatch: actual='$($regProps.DisplayVersion)', expected='$ExpectedVersion'"
    }

    $versionFile = Join-Path $root 'version.txt'
    $versionProcess = Start-Process -FilePath $executable -ArgumentList '--version' `
        -RedirectStandardOutput $versionFile -Wait -PassThru -WindowStyle Hidden
    $versionOutput = if (Test-Path -LiteralPath $versionFile) {
        Get-Content -LiteralPath $versionFile -Raw
    }
    else {
        ''
    }
    if ($versionProcess.ExitCode -ne 0 -or $versionOutput.Trim() -ne "nnDesk $ExpectedVersion") {
        throw "Installed version mismatch: exit=$($versionProcess.ExitCode), output='$versionOutput'"
    }

    # 验证同一安装包支持管理员静默覆盖重装（模拟应用内提权无缝升级事务）。
    if ($VerifySilentDefaults -and (Test-Path -LiteralPath $installLog)) {
        Remove-Item -LiteralPath $installLog -Force
    }
    Invoke-HiddenProcess -FilePath $installerPath -ArgumentList $installArguments
    if ($VerifySilentDefaults) {
        Assert-SilentInstallDefaults -LogPath $installLog -InstallDir $installDir `
            -ManagedVddMarkerPath $managedVddMarkerPath -HadManagedVddMarker $hadManagedVddMarker `
            -Phase 'reinstall' -ExpectBundledVdd:$ExpectBundledVdd
    }
    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'nndesk-update-helper.exe', 'LICENSE.txt', 'README.md')) {
        $path = Join-Path $installDir $relative
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Reinstall removed the payload: $relative"
        }
    }
    if (-not (Test-Path -LiteralPath $machineUninstallKey)) {
        throw "Reinstall removed HKLM uninstall registry key: $machineUninstallKey"
    }

    $uninstaller = Join-Path $installDir 'unins000.exe'
    $uninstallArgs = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
    if ((-not $RunDriverSetup) -and ((-not $VerifySilentDefaults) -or $hadManagedVddMarker)) {
        if ($VerifySilentDefaults -and $hadManagedVddMarker) {
            Write-Host '检测到测试前已存在的托管 VDD 标记：静默卸载追加 /SKIPDRIVERSETUP，跳过驱动清理以保护宿主机预存托管驱动。'
        }
        $uninstallArgs += '/SKIPDRIVERSETUP'
    }
    if (-not $RunHostServiceSetup) {
        $uninstallArgs += '/SKIPHOSTSERVICE'
    }
    Invoke-HiddenProcess -FilePath $uninstaller -ArgumentList $uninstallArgs

    foreach ($relative in @('nnDesk.exe', 'nndesk-host.exe', 'LICENSE.txt', 'README.md', 'drivers')) {
        if (Test-Path -LiteralPath (Join-Path $installDir $relative)) {
            throw "Uninstall left the payload behind: $relative"
        }
    }
    if (Test-Path -LiteralPath $machineUninstallKey) {
        throw "Uninstall left HKLM registry key behind: $machineUninstallKey"
    }
}
finally {
    $resolvedTemp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
    $resolvedRoot = [IO.Path]::GetFullPath($root)
    if ($resolvedRoot.StartsWith($resolvedTemp, [StringComparison]::OrdinalIgnoreCase) -and
        (Split-Path -Leaf $resolvedRoot).StartsWith('nndesk-installer-smoke-', [StringComparison]::Ordinal)) {
        Remove-Item -LiteralPath $resolvedRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host 'Windows admin installer HKLM install/reinstall/uninstall smoke passed.'
