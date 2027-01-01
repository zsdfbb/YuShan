#requires -Version 5.1
<#
.SYNOPSIS
  从本仓库源码构建并安装 ys-agent / ys-weixin-channel（Windows / PowerShell）。

.DESCRIPTION
  install.sh 的 Windows 对应版本：产物是 .exe，链接器是 MSVC 的 link.exe（由 rustc 自己找），
  所以不做 install.sh 里那条 unix 的 `cc` 检查。

.EXAMPLE
  .\scripts\install.cmd                    # 一键：绕开 PowerShell 执行策略（推荐）
  .\scripts\install.ps1                     # 默认装 ys-agent
  .\scripts\install.ps1 weixin-channel      # 装 ys-weixin-channel
  .\scripts\install.ps1 all                 # 两个二进制
  .\scripts\install.ps1 -Dest E:\wsl\tools\bin
  .\scripts\install.ps1 -DryRun             # 只报告将做什么，不构建不落盘
  .\scripts\install.ps1 -Uninstall          # 只删二进制，不碰状态目录
  .\scripts\install.ps1 -NoPath             # 不把安装目录写进用户 PATH
#>


param(
    # ValueFromRemainingArguments：像 install.sh 那样把目标名写在任意位置（可给多个）。
    [Parameter(Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$Targets = @('ys-agent'),
    [string]$Dest,
    [switch]$DryRun,
    [switch]$Uninstall,
    [switch]$NoPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# 输出被重定向到文件时也按 UTF-8 编码，避免中文按控制台代码页变成乱码。
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false) } catch { }

$Root    = Split-Path -Parent $PSScriptRoot
$MinRust = [version]'1.88'                 # 与 Cargo.toml 的 rust-version 一致

function Say([string]$m)  { Write-Host $m }
function Step([string]$m) { Write-Host ''; Write-Host "==> $m" }
function Die([string]$m)  { Write-Host "错误: $m" -ForegroundColor Red; exit 1 }

# 目标表：键是目标名，值给出 crate 目录名 / 产物名 / 状态目录 / 是否依赖 ys-agent。
$Binaries = @{
    'ys-agent'       = @{ Dir = 'apps\ys-agent';       Bin = 'ys-agent.exe';          State = '.yushan';            NeedsAgent = $false }
    'weixin-channel' = @{ Dir = 'apps\weixin-channel'; Bin = 'ys-weixin-channel.exe'; State = '.ys-weixin-channel'; NeedsAgent = $true }
}
$TargetMap = @{
    'ys-agent'       = @('ys-agent')
    'weixin-channel' = @('weixin-channel')
    'all'            = @('ys-agent', 'weixin-channel')
}

# `all` 已是全集，再并写别的目标只说明调用方有误解 —— 直接报错而不是悄悄去重。
$Resolved = New-Object System.Collections.Generic.List[string]
foreach ($t in $Targets) {
    foreach ($part in ($t -split ',')) {
        $key = $part.Trim().ToLower()
        if (-not $key) { continue }
        if (-not $TargetMap.ContainsKey($key)) {
            Die "未知目标: $part（可选 ys-agent / weixin-channel / all）"
        }
        if ($key -eq 'all' -and ($Targets.Count -gt 1 -or ($t -split ',').Count -gt 1)) {
            Die 'all 不能与其它目标同时给（它已包含 ys-agent / weixin-channel）'
        }
        foreach ($n in $TargetMap[$key]) { if (-not $Resolved.Contains($n)) { $Resolved.Add($n) } }
    }
}
if ($Resolved.Count -eq 0) { Die '没有给出目标' }

# 默认装到「已在 PATH 上的 ys-agent 所在目录」（升级原地覆盖），否则退到用户目录。
function Resolve-Dest([string]$d) {
    if ($d) { return [System.IO.Path]::GetFullPath($d) }
    $onPath = Get-Command 'ys-agent.exe' -ErrorAction SilentlyContinue
    if ($onPath -and $onPath.Source) { return (Split-Path -Parent $onPath.Source) }
    if ($env:LOCALAPPDATA) { return (Join-Path $env:LOCALAPPDATA 'Programs\yushan\bin') }
    return (Join-Path $env:USERPROFILE '.local\bin')
}

# 原生命令会往 stderr 写 warning；PS 5.1 在 ErrorActionPreference=Stop 下会把它当终止错误，
# 故调它时临时降级，并用退出码判成败。
function Run-Streamed([string]$exe, [string[]]$argv) {
    $old = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $exe @argv 2>&1 | ForEach-Object {
            if ($_ -is [System.Management.Automation.ErrorRecord]) { Write-Host ("    " + $_.Exception.Message) }
            else { Write-Host ("    " + $_) }
        }
    } finally {
        $ErrorActionPreference = $old
    }
    return $LASTEXITCODE
}

function Get-RustField([string]$name) {
    $out = & rustc -vV 2>$null
    foreach ($line in $out) { if ($line -like "$name`:*") { return ($line -replace "^$name`:\s*", '').Trim() } }
    return $null
}

# rustc 自己找链接器，但缺 VS Build Tools 时只会在构建末尾扔个 link.exe 报错 —— 提前探测并给安装命令。
function Test-MsvcLinker {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere) {
        $out = & $vswhere -products * -latest -property installationPath `
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 2>$null
        if ($out) { return $true }
    }
    if (Get-Command link.exe -ErrorAction SilentlyContinue) { return $true }
    return $false
}

# 写注册表不会通知 explorer ⇒ 它给新终端的仍是旧 PATH，脚本提示的「重开窗口」就不成立。
function Send-EnvironmentChanged {
    if (-not ('Yushan.EnvBroadcast' -as [type])) {
        Add-Type -Namespace Yushan -Name EnvBroadcast -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam, uint flags, uint timeout, out IntPtr result);
'@
    }
    $r = [IntPtr]::Zero
    # HWND_BROADCAST=0xffff, WM_SETTINGCHANGE=0x1A, SMTO_ABORTIFHUNG=2；超时 5s，没响应也不阻挡安装。
    [void][Yushan.EnvBroadcast]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [IntPtr]::Zero, 'Environment', 2, 5000, [ref]$r)
}

# 用户级 PATH 可能是 REG_SZ / REG_EXPAND_SZ：直读写会展平 %USERPROFILE% ⇒ 动注册表原值并按原类型写回。
function Add-ToUserPath([string]$Dir) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (-not $key) { return $false }
    try {
        $raw = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $parts = @($raw -split ';' | Where-Object { $_ })
        $want = $Dir.TrimEnd('\')
        if (($parts | ForEach-Object { $_.TrimEnd('\') }) -contains $want) { return $false }
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        try { $kind = $key.GetValueKind('Path') } catch { }
        $key.SetValue('Path', (($parts + $Dir) -join ';'), $kind)
        return $true
    } finally { $key.Close() }
}

# Git Bash 才跑得动 scripts/cargo-build.sh —— 系统里的 System32\bash.exe 是 WSL，会编出 Linux 产物。
function Find-GitBash {
    $candidates = New-Object System.Collections.Generic.List[string]
    foreach ($base in @($env:ProgramFiles, ${env:ProgramFiles(x86)}, (Join-Path $env:LOCALAPPDATA 'Programs'))) {
        if ($base) { $candidates.Add((Join-Path $base 'Git\bin\bash.exe')) }
    }
    $onPath = Get-Command bash -ErrorAction SilentlyContinue
    if ($onPath -and $onPath.Source) { $candidates.Add($onPath.Source) }
    # Git for Windows 常只把 cmd\git.exe 放进 PATH ⇒ 从它反推 Git 根目录。
    $git = Get-Command git -ErrorAction SilentlyContinue
    if ($git -and $git.Source) {
        $gitRoot = Split-Path -Parent (Split-Path -Parent $git.Source)
        $candidates.Add((Join-Path $gitRoot 'bin\bash.exe'))
        $candidates.Add((Join-Path $gitRoot 'usr\bin\bash.exe'))
    }
    foreach ($p in $candidates) {
        if ((Test-Path -LiteralPath $p) -and ($p -notmatch '(?i)system32\\bash\.exe$')) { return $p }
    }
    return $null
}

function Assert-Toolchain {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Die "找不到 cargo。先装 Rust 工具链： https://rustup.rs"
    }
    if (-not (Get-Command rustc -ErrorAction SilentlyContinue)) {
        Die '找不到 rustc（cargo 在 PATH 里但 rustc 缺失，检查 PATH）'
    }
    $rv = Get-RustField 'release'
    if (-not $rv) { Die 'rustc 起不来（cargo 在 PATH 里但 rustc 无输出）。试 rustup default stable' }
    $ok = $false
    try { $ok = ([version]$rv) -ge $MinRust } catch { $ok = $false }
    if (-not $ok) { Die "rustc $rv 过旧，需 >= $MinRust（edition 2024）。升级：rustup update stable" }
    Say ("    rustc $rv / cargo " + ((& cargo --version) -replace '^cargo\s+', ''))
    $hostLine = Get-RustField 'host'
    if ($hostLine) { Say "    host $hostLine" }
    if ($hostLine -and ($hostLine -like '*-windows-msvc')) {
        if (-not (Test-MsvcLinker)) {
            Die (@(
                '找不到 MSVC 链接器（VS Build Tools）。rustup 只装编译器，链接器靠 VS Build Tools：',
                '    winget install Microsoft.VisualStudio.2022.BuildTools',
                '    或装 Visual Studio 时勾「使用 C++ 的桌面开发」。装完先关掉再重开终端。',
                '    已装但仍报这个错：装一下 vswhere 能看到的那个版本，或用 "x64 Native Tools Command Prompt" 重跑本脚本。'
            ) -join "`n")
        }
        Say '    MSVC 链接器已找到（rustc 自己调 link.exe，不需要 cc —— 无需 install.sh 那条 unix 检查）'
    }
}

# 走仓库的统一入口（AGENTS.md：不裸 cargo build），没 Git Bash 时退回直接 cargo。
function Invoke-Build([string]$Bin) {
    $gate = Join-Path $Root 'scripts\cargo-build.sh'
    $bash = if (Test-Path -LiteralPath $gate) { Find-GitBash } else { $null }
    if ($bash) {
        $unixRoot = $Root -replace '\\', '/'
        $code = Run-Streamed $bash @('-c', 'cd "$1" && ./scripts/cargo-build.sh build --release --locked -p "$2"', '_', $unixRoot, $Bin)
    } else {
        Say '    （没找到 Git Bash，改用 cargo build 直跑）'
        Push-Location $Root
        try { $code = Run-Streamed 'cargo' @('build', '--release', '--locked', '-p', $Bin) }
        finally { Pop-Location }
    }
    if ($code -ne 0) { Die "构建失败（退出码 $code）" }
    $exe = Join-Path $Root "target\release\$Bin.exe"
    if (-not (Test-Path -LiteralPath $exe)) { Die "构建结束但找不到 $exe" }
    return $exe
}

function Install-Binary([string]$Src, [string]$Dst) {
    $dir = Split-Path -Parent $Dst
    if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $aside = "$Dst.old"
    # 上次留下的 .old 若已不被占用就顺手清掉（被占用时删不掉，留着不碍事）。
    if (Test-Path -LiteralPath $aside) { Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }
    if (-not (Test-Path -LiteralPath $Dst)) {
        Copy-Item -LiteralPath $Src -Destination $Dst -Force
        return "已安装：$Dst"
    }
    try {
        Copy-Item -LiteralPath $Src -Destination $Dst -Force -ErrorAction Stop
        return "已覆盖：$Dst"
    } catch {
        # 运行中的 .exe 不能覆盖、但能改名 —— 先改名再写新文件（install.sh 的原子替换在此无解）。
        Move-Item -LiteralPath $Dst -Destination $aside -Force
        Copy-Item -LiteralPath $Src -Destination $Dst -Force
        return "已替换：$Dst（旧文件留在 $aside，占用它的进程退出后可删）"
    }
}

function Test-Binary([string]$Dst) {
    $old = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $Dst --help 2>&1 | Out-Null; $code = $LASTEXITCODE }
    finally { $ErrorActionPreference = $old }
    if ($code -ne 0) { Die "$Dst 自检失败（--help 退出码 $code）" }
}

# ---- 1. 确认是在本仓库里跑 ---------------------------------------------------
if (-not (Test-Path -LiteralPath (Join-Path $Root 'Cargo.toml'))) {
    Die "找不到 $Root\Cargo.toml —— 请在仓库的 checkout 里运行"
}
foreach ($t in $Resolved) {
    $dir = Join-Path $Root $Binaries[$t].Dir
    if (-not (Test-Path -LiteralPath $dir)) {
        Die "$Root 不是 YuShan 仓库（缺 $dir）"
    }
}

$Version = ''
$verLine = Select-String -LiteralPath (Join-Path $Root 'Cargo.toml') -Pattern '^version\s*=\s*"(.+?)"' | Select-Object -First 1
if ($verLine) { $Version = $verLine.Matches[0].Groups[1].Value }

# ---- 2. 卸载：只删二进制，不碰状态目录（会话 / 凭证 / skill 属用户数据）--------
if ($Uninstall) {
    $DstDir = Resolve-Dest $Dest
    foreach ($t in $Resolved) {
        $info = $Binaries[$t]
        $path = Join-Path $DstDir $info.Bin
        if ($DryRun) {
            Say "将删除：$path"
        } elseif (Test-Path -LiteralPath $path) {
            try { Remove-Item -LiteralPath $path -Force
                  Say "已删除：$path" }
            catch { Say "删不掉 $path（正被占用？先关掉在跑的那个进程）：$($_.Exception.Message)" }
        } else {
            Say "$path 不存在，无需卸载"
        }
        $aside = "$path.old"
        if (Test-Path -LiteralPath $aside) { Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }
        Say "（未改动 ~\$($info.State)：用户数据保留）"
    }
    exit 0
}

# ---- 3. 安装计划 -------------------------------------------------------------
$DstDir = Resolve-Dest $Dest

Step '安装计划'
Say ("    目标   : " + ($Resolved -join ' '))
Say ("    源目录 : $Root")
Say ("    安装到 : $DstDir")
Say ("    版本   : " + $(if ($Version) { $Version } else { '未知' }))

if ($DryRun) {
    Step '工具链检查'
    Assert-Toolchain
    Say ''
    foreach ($t in $Resolved) { Say "将构建并安装 $(Join-Path $DstDir $Binaries[$t].Bin)" }
    $inPath = (($env:PATH -split [System.IO.Path]::PathSeparator) |
        Where-Object { $_ } | ForEach-Object { $_.TrimEnd('\') }) -contains $DstDir.TrimEnd('\')
    if ($inPath) {
        Say "$DstDir 已在 PATH 里"
    } elseif ($NoPath) {
        Say "$DstDir 不在 PATH 里（-NoPath：不会自动写）"
    } else {
        Say "将把 $DstDir 追加进用户级 PATH（新终端生效）"
    }
    Say ''
    Say 'dry-run：未构建、未写入任何文件。'
    exit 0
}

# ---- 4. 工具链 ---------------------------------------------------------------
Step '检查工具链'
Assert-Toolchain

# ---- 4.5 PATH：新机器上不写这一步，装完敲 ys-agent 仍然是『找不到』 -------
$PathAdded = $false
$PathAlready = $false
$PathErr = ''
# 给用户照抄的一行（PS 双引号里的 `" 是 cmd 语法、会报错，故只拼一次）。
$manualPathCmd = "[Environment]::SetEnvironmentVariable('Path', '$DstDir;' + " +
    "[Environment]::GetEnvironmentVariable('Path','User'), 'User')"
$pathParts = ($env:PATH -split [System.IO.Path]::PathSeparator) |
    Where-Object { $_ } | ForEach-Object { $_.TrimEnd('\') }
$InPathBefore = $pathParts -contains $DstDir.TrimEnd('\')
# 注册表才是持久事实：目录只在本会话 PATH 里（会话临时加的）时，注册表依旧缺它，
# 只看 $env:PATH 会跳过写入与广播，新终端依旧找不到。
$InRegistryBefore = $false
try {
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
    if ($envKey) {
        try {
            $regRaw = $envKey.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            $regParts = @($regRaw -split ';' | Where-Object { $_ } | ForEach-Object { $_.TrimEnd('\') })
            $InRegistryBefore = $regParts -contains $DstDir.TrimEnd('\')
        } finally { $envKey.Close() }
    }
} catch { }
if (-not $InRegistryBefore) {
    if (-not $NoPath) {
        try { $PathAdded = Add-ToUserPath $DstDir } catch { $PathErr = $_.Exception.Message }
        if (-not $PathErr) {
            # 已在注册表里也算成功（只是当前终端的环境块是旧的），同样广播一次。
            $PathAlready = -not $PathAdded
            try { Send-EnvironmentChanged } catch { }
        }
    }
}
if (-not $InPathBefore) {
    # 当前进程同步一份：后面的『运行期依赖 ys-agent』检查靠它才看得到刚装的文件。
    $env:PATH = "$DstDir;$env:PATH"
}

# ---- 5. 逐目标构建 + 安装 ----------------------------------------------------
foreach ($t in $Resolved) {
    $info = $Binaries[$t]
    $bin  = [System.IO.Path]::GetFileNameWithoutExtension($info.Bin)
    $dst  = Join-Path $DstDir $info.Bin

    Step "构建 $bin（release）"
    $built = Invoke-Build $bin

    Step "安装 $($info.Bin)"
    Say ('    ' + (Install-Binary $built $dst))
    Test-Binary $dst
    Say "    自检通过（--help 退出码 0）：$dst"

    if ($info.NeedsAgent) {
        Step "检查运行期依赖 ys-agent"
        $agentOnPath = Get-Command 'ys-agent.exe' -ErrorAction SilentlyContinue
        if ($agentOnPath -and $agentOnPath.Source) {
            Say "    已找到：$($agentOnPath.Source)"
        } else {
            Say '    警告：PATH 里找不到 ys-agent.exe。'
            Say "    本通道靠 spawn 它来跑回合，缺了它 ``$bin run`` 会直接报错退出。"
            Say '    装它：.\scripts\install.ps1 ys-agent'
        }
    }
}

# ---- 6. 收尾：PATH -----------------------------------------------------------
if ($PathAdded) {
    Say ''
    Say "已把 $DstDir 写进用户级 PATH —— 新开的终端直接敲 ys-agent 就能用。"
    Say '当前这个终端窗口要生效，重开一个新窗口即可。'
} elseif ($PathErr) {
    Say ''
    Say "写用户级 PATH 失败：$PathErr"
    Say "  手动加： $manualPathCmd"
} elseif ($PathAlready) {
    Say ''
    Say "$DstDir 已在用户级 PATH 里（当前终端的环境是旧的）。已通知系统刷新：重开一个终端即可。"
} elseif (-not $InRegistryBefore) {
    Say ''
    Say "提示：$DstDir 不在 PATH 里（-NoPath：没自动写）。要能直接敲 ys-agent，把它加进去："
    Say "  $manualPathCmd"
}

Say ''
Say '下一步：'
foreach ($t in $Resolved) {
    switch ($t) {
        'ys-agent' {
            Say '  [ys-agent]'
            Say '    1) ys-agent           # 交互式 TUI；启动后 /login 选 provider 并填 API key'
            Say '    2) ys-agent -p "这个项目是做什么的"    # 一次性输出'
        }
        'weixin-channel' {
            Say '  [weixin-channel]'
            Say '    1) ys-weixin-channel login          # 终端里出现二维码，手机微信扫它'
            Say '    2) ys-weixin-channel allow <wxid>   # 白名单默认全拒，加自己'
            Say '    3) ys-weixin-channel run            # 前台长轮询'
        }
    }
}
Say ''
Say "升级：git pull; .\scripts\install.ps1 $($Resolved -join ' ')"
