#Requires -Version 5.1
# Getting Node and dsh onto the machine, on behalf of `src-tauri/src/dsh.rs`.
# One implementation rather than two — a Rust copy would be comparing SHA256
# sums and unpacking Node zips all over again.
#
# Nothing here runs at install time any more. `src-tauri/installer-hooks.nsh`
# calls this script for `uninstall` and nothing else: what to install, and into
# which of the machine's Nodes, is a question the app asks on the first launch,
# where there is a window to ask it in. See `src-tauri/src/setup.rs`.
#
# Nothing here needs elevation, which is the point of downloading the standalone
# Node zip rather than running the official MSI. The zip goes under
# %LOCALAPPDATA%, and `npm install -g` writes to a per-user prefix. The only
# thing touched outside our own directory is HKCU\Environment's Path: to take
# back off it the entries older versions added (see `Remove-Path`), and to add
# the one directory of `dsh`/`pnpm` forwarders while the Node in use is ours
# (see `Add-Shims`).
#
# No mode here picks a Node. `switch` and `install-dsh` are handed the one the
# user chose in the app's chooser, and `install-node` is the case where the user
# asked for a fresh one because nothing on the machine would do. Updating is a
# different matter: whoever installed the dsh, it is one `npm install -g` in some
# prefix, so `update` replaces it in place in the prefix it is actually in. What
# this script installed is written down in `bootstrap.json`, which is what keeps
# `uninstall` off a Node it did not put there.
#
# Output is plain text for the uninstaller's detail log. Pass `-Progress` and it
# also emits `::status <text>` and `::progress <percent>` lines for the app's
# loading page to parse, and switches stdout to UTF-8 — see `Bootstrap` in
# `src-tauri/src/dsh.rs`. Without it stdout stays in the ANSI code page, which
# is what NSIS decodes `nsExec::ExecToLog` output as.
#
# This file must stay UTF-8 with a BOM. Windows PowerShell 5.1 reads a BOM-less
# file in the ANSI code page, which turns every message below into mojibake.

[CmdletBinding()]
param(
    # `update` moves an existing dsh to the newest release. `uninstall` removes
    # what the switches below name, and only what this script installed.
    # `unlink-plugin` takes the app's own dsh plugin back out of the user's
    # profile, and is the one mode the uninstaller runs whatever the user
    # answers to the questions below — see `Remove-BundledPlugin`.
    #
    # The four after them are the interactive setup the app's loading page drives
    # when a launch finds no dsh to run — see `setup.rs`. `list` enumerates every
    # Node on the machine and prints one JSON line of what it found, for the app
    # to turn into a chooser. `switch` adopts a Node that already has dsh:
    # nothing to download, nothing installed, just the marker. `install-dsh` runs
    # `npm install -g` against a Node the user picked. `install-node` is the
    # no-Node-at-all case: download one of ours, then install dsh into it.
    #
    # `uninstall-dsh`, `remove-node` and `delete-node` are the same panel's undo,
    # reachable from the runtime menu item rather than only from a launch that
    # cannot start. All three are explicit where `uninstall`'s switches are not:
    # `uninstall-dsh` takes dsh out of the Node named by `-NodeExe`, whichever of
    # the machine's Nodes that is, `remove-node` deletes the Node this script
    # unpacked and nothing else, and `delete-node` deletes one version a version
    # manager installed — see `Remove-Node` for the narrow set of Nodes that is.
    # `uninstall` works off the marker, so it can only ever act on the one dsh the
    # app happens to have recorded — fine for an uninstaller, useless for a
    # machine with a dsh in three Nodes.
    #
    # None of them puts a Node on the user's PATH. See the note above
    # `Remove-Path`, and `Add-Shims` for the one entry that does go on it.
    #
    # `link` puts that entry up for a machine whose Node this script unpacked
    # before the entry existed; the app runs it once.
    #
    # There is no default. There used to be — `install`, a mode that picked a
    # Node itself and installed dsh into it — and a bare run of this script is
    # not a thing that should still be able to change the machine.
    [Parameter(Mandatory)]
    [ValidateSet('update', 'uninstall', 'unlink-plugin', 'list', 'switch', 'install-dsh',
        'install-node', 'uninstall-dsh', 'remove-node', 'delete-node', 'link')]
    [string] $Mode,

    # `update` only: the npm global prefix holding the dsh to replace. The app
    # resolves it from the copy it is actually running — see `prefix_of` in
    # `src-tauri/src/dsh.rs` — because a dsh the user installed themselves sits
    # in their own prefix, not in the one this script would default to. Empty
    # falls back to the marker's prefix, and then to npm's own default.
    [string] $Prefix = '',

    # `switch`, `install-dsh`, `uninstall-dsh` and `delete-node` only: the
    # `node.exe` the user chose in the runtime panel. Everything this script needs
    # — npm, the prefix, the dsh that is or will be there, the version directory
    # holding it — hangs off it.
    [string] $NodeExe = '',

    # The answer to "you have a registry of your own; use it, or ours?", which
    # the app asks once and remembers -- see `settings.rs`. Empty is a machine
    # nobody has put the question to, and keeps the behaviour that predates it:
    # a configured registry is deferred to.
    [ValidateSet('', 'own', 'auto')]
    [string] $Registry = '',

    # Which line of dsh releases to install: the release candidates, or the
    # alpha that runs ahead of them. The app stores the answer and passes it on
    # every mode that fetches -- see `settings.rs` and `run` in
    # `src-tauri/src/dsh.rs`.
    #
    # `rc` is the default and is what an install with no flag has always taken.
    # It has to stay that way: this script is also run by the installer hooks
    # and by hand, and neither has a preference to read, so the absence of an
    # answer must never be able to put anyone onto the alpha line.
    [ValidateSet('rc', 'alpha')]
    [string] $Channel = 'rc',

    # `rc` only: the npm tag the release candidates are read from when it is
    # not `latest`. Upstream puts a new version's rcs under `next` before it
    # moves `latest`; the app reads both and passes `next` when that is the one
    # ahead -- see `Tags` in `src-tauri/src/dsh.rs`. Empty keeps `latest`.
    [ValidateSet('', 'latest', 'next')]
    [string] $RcTag = '',

    # `uninstall` only. Node cannot go without dsh going too: dsh is a Node
    # program, and leaving it behind would leave a command that cannot run.
    [switch] $RemoveDsh,
    [switch] $RemoveNode,

    # Emit machine-readable progress alongside the human log, in UTF-8.
    [switch] $Progress,

    # The language of what reaches the window: the status line and the error.
    # The app passes the one its own page is in; see `run` in
    # `src-tauri/src/dsh.rs`. Chinese without it, which is what the uninstaller
    # and a run by hand have always had. The log stays Chinese either way.
    [ValidateSet('zh', 'en')]
    [string] $Lang = 'zh'
)

$ErrorActionPreference = 'Stop'
# Invoke-WebRequest's own progress bar repaints the host on every chunk and can
# cost more than the transfer does. `Fetch` reports progress itself.
$ProgressPreference = 'SilentlyContinue'
# Windows PowerShell 5.1 still defaults to SSL3/TLS1.0 on some builds, which
# nodejs.org and every mirror below refuse.
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

if ($Progress) {
    [Console]::OutputEncoding = [Text.Encoding]::UTF8
}

$Package = '@deepseek-ai/dsh'

# One sentence in the language `-Lang` names, Chinese first, the way `t!` in the
# app is written. Defined this early because the registry labels below use it.
function T([string] $Zh, [string] $En) {
    if ($Lang -eq 'en') { return $En }
    return $Zh
}

# The npm dist-tag `-Channel` names. Not the same word: the release candidates
# are published under `latest`, not under `rc`, and `@deepseek-ai/dsh@rc` is a
# tag that does not exist. `Channel::tag` in `src-tauri/src/settings.rs` holds
# the other half of this mapping and a test pins the two together.
#
# `-RcTag` refines the rc line and nothing else: it cannot move an alpha machine.
$Tag = if ($Channel -eq 'alpha') { 'alpha' } elseif ($RcTag) { $RcTag } else { 'latest' }

# dsh forwards plugin installs to pnpm, so a machine running dsh ends up with one
# too — put in beside dsh by `Install-Pnpm` when this script installs dsh, and
# otherwise on demand by `ensure_pnpm` in `plugins.rs`, into whichever prefix the
# running dsh sits in. What the uninstall side needs to know is which prefixes
# hold *our* pnpm rather than one the user put there themselves, and that is
# what the file below records. Those two write it beside their install and
# nothing else ever writes one, so a pnpm without it is the user's and is never
# touched from here.
$Pnpm = 'pnpm'
# What is installed: the major dsh itself is developed against (its repository
# pins `packageManager: pnpm@11`). Also the small one: 11 is a single JS package,
# while 12 is a wrapper plus fourteen per-platform native packages and a 54 MB
# binary, which turned a first plugin install into minutes. `ensure_pnpm` in
# `plugins.rs` and `install-deps.sh` name the same major.
$PnpmSpec = 'pnpm@11'

# The app's own dsh plugin, by the name it installs under. Written down here
# because by the time `unlink-plugin` runs, the manifest that would have said it
# has been deleted along with the rest of the installation directory.
$SignalPlugin = 'dsh-desktop-signal'
$PnpmMark = '.dsh-owns-pnpm'

# The same directory Tauri resolves as `app_local_data_dir()` and
# `installer-hooks.nsh` builds out of `$LOCALAPPDATA` and `${BUNDLEID}`. All
# three have to agree.
$Identifier = 'ai.deepseek.dsh.desktop'
$AppDir = Join-Path $env:LOCALAPPDATA $Identifier
$NodeDir = Join-Path $AppDir 'node'
$Marker = Join-Path $AppDir 'bootstrap.json'

# Pinned rather than resolved from `latest-v24.x`, so that what a user gets is a
# visible commit here rather than whatever nodejs.org was serving that day.
$NodeVersion = '24.19.0'

# What an existing Node has to be for us to use it instead of installing our
# own. dsh declares no `engines` field itself, but its direct dependency
# commander@15 does — `>=22.12.0` — so anything under that will not run dsh at
# all. Kept a little above that floor rather than pinned to it exactly.
#
# Has to match `NODE_MINIMUM` in `install-deps.sh`: this decides whether a
# machine downloads 30 MB of Node it did not need, and the two answering
# differently means the same Node is fine on one platform and not on another.
$NodeMinimum = [version] '22.19.0'

# The mirrors that carry Node's own layout — same paths, same SHASUMS256.txt.
# Which one is used is decided by measuring them (see `Sort-Mirrors`); this order
# is only what a machine where nothing could be measured falls back to. Each was
# checked against `v$NodeVersion`, sums included; Tsinghua's `nodejs-release` was
# left out because it does not carry that version.
#
# Aliyun answers GET but refuses HEAD, which costs nothing here — `Fetch` and
# `Measure-Mirror` only ever issue a GET — but is worth knowing before probing it
# by hand.
$NodeMirrors = @(
    'https://nodejs.org/dist'
    'https://registry.npmmirror.com/-/binary/node'
    'https://mirrors.aliyun.com/nodejs-release'
    'https://mirrors.huaweicloud.com/nodejs'
)

# `$null` is whatever npm resolves on its own, which is the user's own `.npmrc`
# if they have one. Which of these is used is decided by measuring them (see
# `Sort-Registries`), with the one exception that keeps a `.npmrc` pointing
# somewhere of the user's own choosing: a private mirror or a corporate proxy is
# there for a reason, may be the only route out of the network at all, and so is
# never raced against anything.
#
# There is no Aliyun entry because there is no Aliyun registry left to point at:
# `mirrors.aliyun.com/npm/` 404s even for unscoped packages, and
# `npm.aliyun.com` does not resolve. npmmirror below is the Alibaba-run mirror
# that succeeded it.
$Registries = @(
    @{ Label = (T '默认源' 'default registry'); Url = $null }
    @{ Label = 'npmmirror'; Url = 'https://registry.npmmirror.com/' }
    @{ Label = (T '腾讯云' 'Tencent Cloud'); Url = 'https://mirrors.cloud.tencent.com/npm/' }
    @{ Label = (T '华为云' 'Huawei Cloud'); Url = 'https://mirrors.huaweicloud.com/repository/npm/' }
)

# What `$null` above resolves to when npm is left to itself and has nothing
# configured. Recognised rather than assumed: it is the difference between a
# default worth racing and a choice worth respecting.
$PublicRegistry = 'https://registry.npmjs.org/'

# How long one probe request may take before that source is written off. Two
# requests per source and four sources, so this is a quarter of the worst case a
# measurement can cost — and a source that cannot serve 5 KB of metadata inside it
# is not the one to start 185 MB with.
$ProbeTimeout = 4000

# How long to keep reading from a Node mirror before deciding how fast it is, and
# how much to read at most. The bytes are thrown away, so the cap is what bounds
# the cost: four mirrors on a fast connection spend a second or two and 8 MB to
# choose between 30 MB downloads that can differ by minutes.
$ProbeSeconds = 1.2
$ProbeBytes = 2MB

# How many packages a dsh install pulls, for the progress bar to divide by. npm
# reports nothing usable to drive one, so what fills the bar is how many
# tarballs have come back against how many are expected. Approximate by
# construction, and held short of the end rather than allowed to claim more than
# it knows.
#
# The log alone cannot carry the bar to the end, though. npm logs each package
# twice -- its metadata while it resolves the tree, its tarball as it starts
# unpacking it -- and then goes quiet while the files are written. For
# 0.2.1-rc.2 that is 63,000-odd files and, on a Windows machine with a virus
# scanner reading each one, four minutes in which the log says nothing at all.
# A bar driven by the log alone sat at the ceiling for all of them, long enough
# to look hung and be closed -- which killed npm part way through replacing the
# dsh that was there, and left none.
#
# So the bar has three parts: the metadata lines, the tarball lines, and then
# the files on disk, counted every couple of seconds in the directory npm is
# writing the package into, against how many the dsh being replaced had. Each
# share is roughly how long that part took on the install that went wrong.
$PackageCount = 600
$ResolveShare = 0.2
$FetchShare = 0.2
$WriteShare = 0.6
# What a fresh install expects to write, with no dsh already there to count.
$FileCount = 64000
$CountEvery = [TimeSpan]::FromSeconds(2)
$ProgressCeiling = 99

# ---------------------------------------------------------------- reporting --

# Write-Host rather than the output stream throughout: everything here is for a
# human to read, and a function's return value is the one thing it must not
# become.
function Say([string] $Text) {
    Write-Host $Text
}

# One percentage, spelled the way `run` in `src-tauri/src/dsh.rs` parses it:
# `f64::from_str`, which takes `45.5` and nothing else.
#
# Not `-f '{0:N1}'`, which is what this was. The format operator goes through
# `CurrentCulture`, and .NET takes that from the machine's regional settings — so
# on a French or German Windows the same call emitted `::progress 45,5`, the
# parse failed, and every one of these lines was dropped. The bar then sat where
# it was for the whole of a Node download and a dsh install, on those machines
# only. `install-deps.sh` prints the number as given and was never affected.
function Percent([double] $Value) {
    return $Value.ToString('F1', [Globalization.CultureInfo]::InvariantCulture)
}

# A line for the log and, when asked, a line for the loading page. A negative
# percentage puts the progress bar away.
function Step([string] $Text, [double] $Percent = -1) {
    if ($Text) {
        Say $Text
        if ($Progress) { Write-Host "::status $Text" }
    }
    if ($Progress) { Write-Host ('::progress ' + (Percent $Percent)) }
}

function Report([double] $Percent) {
    if ($Progress) { Write-Host ('::progress ' + (Percent $Percent)) }
}

function Fail([string] $Text) {
    Say ((T '错误：' 'Error: ') + $Text)
    if ($Progress) { Write-Host "::error $Text" }
    exit 1
}

# Run a native command, mirroring everything it prints into the log, and answer
# whether it succeeded.
#
# `$ErrorActionPreference` is dropped to Continue for the duration: PowerShell
# 5.1 wraps a native command's stderr in ErrorRecords when it is merged into the
# pipeline, and under Stop those become terminating errors for output that is
# only a progress log.
function Invoke-Native([string] $Exe, [string[]] $Arguments, [scriptblock] $OnLine) {
    $was = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $Exe @Arguments 2>&1 | ForEach-Object {
            $line = [string] $_
            if ($OnLine) { & $OnLine $line }
            Say $line
        }
        return ($LASTEXITCODE -eq 0)
    } finally {
        $ErrorActionPreference = $was
    }
}

# `Invoke-Native`, for a command that can go quiet for minutes: `$OnTick` runs
# about every `$Every` whether or not anything was printed. A pipeline only
# hands over control when a line arrives, so the child is started by hand and
# its two streams are read a line at a time, waiting at most `$Every` for each.
#
# Every line goes through `$OnLine` and the log here, on this thread: callbacks
# from the process's own reader threads would run with no runspace, which
# Windows PowerShell 5.1 does not survive.
function Invoke-Watched([string] $Exe, [string[]] $Arguments, [scriptblock] $OnLine, [scriptblock] $OnTick, [TimeSpan] $Every) {
    $start = New-Object Diagnostics.ProcessStartInfo
    $start.FileName = $Exe
    # Quoted the way `CommandLineToArgvW` reads it back, which is how Node
    # splits its command line: a path under `Program Files` is one argument.
    $start.Arguments = ($Arguments | ForEach-Object {
            if ($_ -match '[\s"]') { '"' + ($_ -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"' } else { $_ }
        }) -join ' '
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    $start.StandardErrorEncoding = [Text.Encoding]::UTF8

    $process = [Diagnostics.Process]::Start($start)
    $streams = @($process.StandardOutput, $process.StandardError)
    $reading = @{}
    foreach ($stream in $streams) { $reading[$stream] = $stream.ReadLineAsync() }

    $ticked = [Diagnostics.Stopwatch]::StartNew()
    while ($reading.Count) {
        [void] [Threading.Tasks.Task]::WaitAny([Threading.Tasks.Task[]] @($reading.Values), $Every)
        foreach ($stream in @($reading.Keys)) {
            $task = $reading[$stream]
            if (-not $task.IsCompleted) { continue }
            $line = $task.Result
            if ($null -eq $line) {
                $reading.Remove($stream)
                continue
            }
            if ($OnLine) { & $OnLine $line }
            Say $line
            $reading[$stream] = $stream.ReadLineAsync()
        }
        if ($ticked.Elapsed -ge $Every) {
            & $OnTick
            $ticked.Restart()
        }
    }

    $process.WaitForExit()
    return ($process.ExitCode -eq 0)
}

# How many files are under `$Dir`, or `$null` while it is not there to count --
# npm moves a package aside and back as it replaces it.
function Count-Files([string] $Dir) {
    try {
        if (-not [IO.Directory]::Exists($Dir)) { return $null }
        $count = 0
        foreach ($file in [IO.Directory]::EnumerateFiles($Dir, '*', [IO.SearchOption]::AllDirectories)) { $count++ }
        return $count
    } catch {
        # A directory npm removed in the middle of the walk.
        return $null
    }
}

# ------------------------------------------------------------------- marker --

# What this script installed, so that `uninstall` can leave alone what it did
# not. Absent until something is actually installed — a machine that already had
# both Node and dsh gets nothing written and nothing removed.
function Read-Marker {
    if (-not (Test-Path -LiteralPath $Marker)) { return @{} }
    try {
        $json = Get-Content -LiteralPath $Marker -Raw -Encoding UTF8
        $read = @{}
        # PS 5.1's ConvertFrom-Json has no -AsHashtable.
        foreach ($field in (ConvertFrom-Json $json).PSObject.Properties) {
            $read[$field.Name] = $field.Value
        }
        return $read
    } catch {
        return @{}
    }
}

function Write-Marker([hashtable] $State) {
    New-Item -ItemType Directory -Force -Path $AppDir | Out-Null
    # Not `Out-File -Encoding utf8`. This runs under Windows PowerShell 5.1 —
    # `powershell.exe`, which is what both the NSIS hook and the app invoke it
    # with — where that spelling means UTF-8 *with* a BOM, and `serde_json` on
    # the reading end refuses to parse one. The app fell back to an empty
    # bootstrap and reported no dsh at all on exactly the machines that have no
    # other way to find it: the ones this script installed a Node onto, which is
    # nothing on any PATH. See `marker` in `dsh.rs`, which strips a BOM off the
    # files this already wrote.
    $json = $State | ConvertTo-Json
    [IO.File]::WriteAllText($Marker, $json, (New-Object Text.UTF8Encoding $false))
}

# ------------------------------------------------------------------ probing --

# Which source to use, measured rather than assumed.
#
# Before this the lists above were tried in order and only ever moved on from
# when one had *failed*, so a source that answered slowly was used to the end.
# What follows measures each of them first and starts with the fastest — and
# keeps the rest, in that order, as what to fall back to when the fastest one
# turns out not to work after all.
#
# The two measurements are deliberately different, because the two downloads
# are. Node is one 30 MB archive, where bandwidth is the whole story, so a
# mirror is judged by how fast it actually serves that archive. dsh is 600
# requests of which its own tarball is 32 KB, where the answer time of each
# request is the story, so a registry is judged by how quickly it serves a fixed
# small workload rather than by a bandwidth figure that would not predict much.

# One probe request, read to the end and handed back. Nothing is written to disk
# and nothing is cached: the timing is the result, and the body is only read
# because a response nobody reads is not a response that has arrived.
function Read-Probe([string] $Url) {
    $request = [Net.HttpWebRequest]::Create($Url)
    $request.Timeout = $ProbeTimeout
    $request.ReadWriteTimeout = $ProbeTimeout
    $request.UserAgent = 'dsh-desktop-installer'

    $reply = $request.GetResponse()
    try {
        $reader = [IO.StreamReader]::new($reply.GetResponseStream())
        try {
            return $reader.ReadToEnd()
        } finally {
            $reader.Dispose()
        }
    } finally {
        $reply.Dispose()
    }
}

# How long a registry takes over a fixed workload: dsh's own metadata, and then
# the tarball that metadata names. Both are small — the dsh package is 32 KB, the
# 185 MB is its dependencies — so what comes out is how quickly this source
# answers, which for an install that makes 600 requests of exactly this shape is
# the number that matters. Around 40 KB per source, against the several MB a
# bandwidth test would have cost.
#
# Seconds, or `$null` for a source that failed or timed out — either way not one
# to start with.
function Measure-Source([string] $Url) {
    $base = $Url.TrimEnd('/') + '/'
    $clock = [Diagnostics.Stopwatch]::StartNew()
    try {
        $meta = Read-Probe "$base$Package/latest"
        # `dist.tarball` as this source itself published it: every mirror rewrites
        # that field onto its own host or CDN, which is where npm would then go,
        # so following it measures the path the install actually takes.
        #
        # Resolved against the registry, because Huawei's is a path rather than a
        # URL — `/@deepseek-ai/dsh/-/dsh-0.1.0-rc.7.tgz` — which npm reads
        # relative to the registry it asked, and so does this.
        #
        # The leading slash comes off first, or the registry's own path would come
        # off with it: rooted at the host, Huawei's answers 200 with an 11 KB page
        # that is not the tarball, and a probe measuring that is not measuring the
        # same workload as the others. An absolute URL is unaffected and stays
        # exactly as it was published.
        $tarball = (ConvertFrom-Json $meta).dist.tarball
        if (-not $tarball) { return $null }
        Read-Probe ([Uri]::new([Uri] $base, $tarball.TrimStart('/'))).AbsoluteUri | Out-Null
    } catch {
        return $null
    }
    return $clock.Elapsed.TotalSeconds
}

# How fast a Node mirror serves the very archive that is about to be downloaded,
# in bytes per second. The read is abandoned after `$ProbeSeconds` or
# `$ProbeBytes`, whichever comes first, so a fast mirror is measured on a couple
# of megabytes and a slow one costs a second.
#
# Connecting counts against the mirror — the clock starts before the request —
# but the read window does not, so a mirror that answers slowly and then serves
# quickly is marked down rather than written off.
#
# `$null` for a mirror that never answered.
function Measure-Mirror([string] $Url) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    try {
        $request = [Net.HttpWebRequest]::Create($Url)
        $request.Timeout = $ProbeTimeout
        $request.ReadWriteTimeout = $ProbeTimeout
        $request.UserAgent = 'dsh-desktop-installer'
        $reply = $request.GetResponse()
    } catch {
        return $null
    }

    $answered = $clock.Elapsed.TotalSeconds
    try {
        $stream = $reply.GetResponseStream()
        $buffer = [byte[]]::new(128 * 1024)
        $done = 0L

        while ($done -lt $ProbeBytes -and
            ($clock.Elapsed.TotalSeconds - $answered) -lt $ProbeSeconds) {
            $read = $stream.Read($buffer, 0, $buffer.Length)
            if ($read -le 0) { break }
            $done += $read
        }

        if ($done -le 0) { return $null }
        return $done / $clock.Elapsed.TotalSeconds
    } catch {
        return $null
    } finally {
        # Abandoned mid-body, so the connection is dropped rather than left to
        # read out the remaining 30 MB of an archive nobody wanted.
        $request.Abort()
        $reply.Dispose()
    }
}

# A speed a human reads without counting decimal places: MB/s once there is more
# than one of them, and KB/s below that, where `0.0 MB/s` would be the whole
# answer for every mirror worth ranking against each other.
function Format-Speed([double] $BytesPerSecond) {
    if ($BytesPerSecond -ge 1MB) {
        return ('{0:N1} MB/s' -f ($BytesPerSecond / 1MB))
    }
    return ('{0:N0} KB/s' -f ($BytesPerSecond / 1KB))
}

# The Node mirrors in the order to try them, fastest first, with the ones that
# never answered at the back — still there, because a mirror that refuses a probe
# can be the one that ends up serving the file.
function Sort-Mirrors([string] $Name) {
    Step (T '正在测试 Node 镜像的速度…' 'Measuring the Node mirrors…') 0

    # `Order` is what keeps mirrors that measured the same — the ones that
    # measured nothing at all, usually — in the order they are declared above.
    # Sort-Object is not a stable sort before PowerShell 6.2, and without a second
    # key it shuffles them.
    $order = 0
    $timed = foreach ($mirror in $NodeMirrors) {
        # Not `$host`, which is PowerShell's own read-only variable for the shell
        # it is running in.
        $where = [Uri]::new($mirror).Host
        # Named as it is measured, not only once it has answered. Four probes at
        # up to `$ProbeTimeout` each is half a minute in which one unchanging
        # line and a bar that has not moved are indistinguishable from a hang.
        Step (T "正在测试 $where…" "Measuring $where…") 0
        $speed = Measure-Mirror "$mirror/v$NodeVersion/$Name.zip"
        if ($null -eq $speed) {
            Say "$where：太慢或连不上"
        } else {
            Say "$where：约 $(Format-Speed $speed)"
        }
        $entry = [pscustomobject]@{ Mirror = $mirror; Speed = $speed; Order = $order }
        $order++
        $entry
    }

    $sorted = @($timed | Sort-Object `
            -Property @{ Expression = { if ($null -eq $_.Speed) { -1 } else { $_.Speed } }; Descending = $true },
        @{ Expression = 'Order'; Descending = $false })
    if ($null -ne $sorted[0].Speed) {
        Say "最快的是 $([Uri]::new($sorted[0].Mirror).Host)，就用它。"
    }
    return @($sorted | ForEach-Object { $_.Mirror })
}

# The registries in the order to try them, fastest first.
#
# Not measured at all when npm is configured to a registry of the user's own and
# that is the source to use: it is used first whatever it would have scored, and
# racing three mirrors it is going to beat anyway would only add its own timeouts
# to an install on a network where they are all blocked.
#
# `-Registry` carries the user's answer to which of the two it is, asked once by
# the app and remembered there. Empty -- an older app, or a machine nobody has
# put the question to -- defers to a configured registry, which is what this did
# before there was a question to answer.
function Sort-Registries([string] $Exe, [string] $Cli, [double] $At) {
    $configured = Get-Registry $Exe $Cli
    if ($configured -and $configured.TrimEnd('/') -eq $PublicRegistry.TrimEnd('/')) {
        $configured = ''
    }

    if ($configured -and $Registry -ne 'auto') {
        Say "检测到你自己配置的 npm 源（$configured），优先用它，不参与测速。"
        return $Registries
    }

    # Asked for ours over one of their own. The first entry means "let npm
    # decide", and npm would decide on the very registry this was told to pass
    # over -- so it is spelled out instead, and relabelled, because the word
    # 默认 would now name something that is not this machine's default.
    $sources = $Registries
    if ($configured) {
        Say "按你的选择，这次不使用 .npmrc 里的源（$configured）。"
        $sources = @(@{ Label = (T 'npm 官方' 'npm public registry'); Url = $PublicRegistry }) + $Registries[1..($Registries.Count - 1)]
    }

    Step (T '正在测试各个源的速度…' 'Measuring the registries…') $At

    $order = 0
    $timed = foreach ($source in $sources) {
        # The default source is npm's own, and npm's own is the public registry —
        # the branch above is what handles it being anything else.
        $url = if ($source.Url) { $source.Url } else { $PublicRegistry }
        # See `Sort-Mirrors`. This is the round an `install-dsh` waits on, and
        # `$At` is 0 there, so without this it is a bar pinned at zero.
        Step (T "正在测试 $($source.Label)…" "Measuring $($source.Label)…") $At
        $seconds = Measure-Source $url
        if ($null -eq $seconds) {
            Say "$($source.Label)：太慢或连不上"
        } else {
            Say ('{0}：{1:N1} 秒' -f $source.Label, $seconds)
        }
        $entry = [pscustomobject]@{ Source = $source; Seconds = $seconds; Order = $order }
        $order++
        $entry
    }

    # A source that could not be measured goes to the back rather than out: the
    # measurement decides what to start with, not what is allowed to work. `Order`
    # is the tie-break that keeps those in the order declared above; see
    # `Sort-Mirrors` for why it has to be spelled out.
    $sorted = @($timed | Sort-Object `
            -Property @{ Expression = { if ($null -eq $_.Seconds) { [double]::MaxValue } else { $_.Seconds } } },
        Order)
    if ($null -ne $sorted[0].Seconds) {
        Say "最快的是 $($sorted[0].Source.Label)，就用它。"
    }
    return @($sorted | ForEach-Object { $_.Source })
}

# --------------------------------------------------------------------- node --

# The Node an update runs npm with, when the marker's pair is gone or was never
# written. It asks no version question, unlike everything the chooser drives: the
# minimum decides whether a Node is worth *installing dsh into*, and an update
# installs nothing — it replaces a dsh that is already here, with the npm beside
# whatever Node put it there. Refusing a Node a few releases short of the minimum
# would leave exactly that install permanently un-updatable, which is the case
# this whole path exists for.
function Find-AnyNode {
    $ours = Join-Path $NodeDir 'node.exe'
    if (Test-Path -LiteralPath $ours) { return $ours }

    Sync-Path
    $found = Get-Command node -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($found) { return $found.Source }

    return $null
}

function Test-NodeVersion([string] $Exe) {
    $text = Get-NodeVersion $Exe
    if (-not $text) { return $false }
    try {
        return ([version] $text) -ge $NodeMinimum
    } catch {
        return $false
    }
}

# The version a Node reports, as bare `24.19.0` — or `$null` for one that would
# not answer. Split out of [`Test-NodeVersion`] because the setup panel shows the
# number, not only the yes/no of whether it is new enough, and because listing
# every Node on the machine needs the string rather than the verdict.
#
# `$ErrorActionPreference` is dropped to Continue for the call, for the reason
# `Invoke-Native` drops it: under Windows PowerShell 5.1 a native command's
# stderr becomes ErrorRecords even when redirected to `$null`, and under Stop
# the first one throws. A Node that prints a warning on its way to the version
# — a deprecated flag in `NODE_OPTIONS` is enough — was caught below as no
# Node at all, and the chooser told the user their machine had none. What
# decides is the exit code and what reached stdout.
function Get-NodeVersion([string] $Exe) {
    $was = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $printed = & $Exe --version 2>$null
    } catch {
        return $null
    } finally {
        $ErrorActionPreference = $was
    }
    if ($LASTEXITCODE -ne 0 -or -not $printed) { return $null }

    # `v24.19.0`, and the `-pre` suffix a nightly carries, which [version] would
    # choke on.
    return ([string] $printed).Trim().TrimStart('v').Split('-')[0]
}

# Download `Url` to `Path`, reporting how far along it is between `From` and
# `To` on the caller's scale. A stream copy rather than
# `Invoke-WebRequest -OutFile` so that there is something to report at all.
function Fetch([string] $Url, [string] $Path, [double] $From, [double] $To) {
    $request = [Net.HttpWebRequest]::Create($Url)
    $request.Timeout = 30000
    # Per read, not for the whole body: a stall of 30 seconds gives up on this
    # mirror for the next one, rather than the default five minutes per stall.
    $request.ReadWriteTimeout = 30000
    $request.UserAgent = 'dsh-desktop-installer'

    $reply = $request.GetResponse()
    $stream = $reply.GetResponseStream()
    $file = [IO.File]::Create($Path)
    try {
        $total = $reply.ContentLength
        $buffer = [byte[]]::new(128 * 1024)
        $done = 0L
        $reported = [DateTime]::UtcNow

        while (($read = $stream.Read($buffer, 0, $buffer.Length)) -gt 0) {
            $file.Write($buffer, 0, $read)
            $done += $read

            # Once a second. The report goes through a pipe and out to a
            # webview, and a repaint per 128 KB chunk is a repaint every few
            # milliseconds.
            if ($total -gt 0 -and ([DateTime]::UtcNow - $reported).TotalSeconds -ge 1) {
                $reported = [DateTime]::UtcNow
                Report ($From + ($To - $From) * ($done / $total))
            }
        }
    } finally {
        $file.Dispose()
        $stream.Dispose()
        $reply.Dispose()
    }
}

# Put a Node under `$NodeDir`, from the fastest mirror that answers with an
# archive whose hash matches what that same mirror published.
function Install-Node {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
    $name = "node-v$NodeVersion-win-$arch"
    $scratch = Join-Path ([IO.Path]::GetTempPath()) ('dsh-node-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $scratch | Out-Null

    try {
        $installed = $false
        foreach ($mirror in (Sort-Mirrors $name)) {
            $base = "$mirror/v$NodeVersion"
            $zip = Join-Path $scratch "$name.zip"

            try {
                Step (T "正在下载 Node $NodeVersion（$([Uri]::new($mirror).Host)）…" "Downloading Node $NodeVersion ($([Uri]::new($mirror).Host))…") 0
                Fetch "$base/$name.zip" $zip 0 30

                Step (T '正在校验 Node…' 'Verifying Node…') 32
                $sums = Join-Path $scratch 'SHASUMS256.txt'
                Fetch "$base/SHASUMS256.txt" $sums 32 33

                $wanted = Get-Content -LiteralPath $sums |
                    Where-Object { $_ -match "\s\*?$([regex]::Escape("$name.zip"))\s*$" } |
                    ForEach-Object { $_.Split(' ')[0] } |
                    Select-Object -First 1
                if (-not $wanted) { throw "这个源没有发布 $name.zip 的校验和" }

                $have = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
                if ($have -ne $wanted.Trim().ToUpperInvariant()) {
                    throw '下载的 Node 校验和不匹配'
                }

                Step (T '正在解压 Node…' 'Unpacking Node…') 35
                # System32's bsdtar reads zips and is several times faster than
                # Expand-Archive on an archive of this many small files. Named
                # outright because a bare `tar` finds Git for Windows' GNU tar
                # first on some machines, and that one cannot read a zip.
                $tar = Join-Path $env:SystemRoot 'System32\tar.exe'
                if (Test-Path -LiteralPath $tar) {
                    & $tar -xf $zip -C $scratch | Out-Null
                    if ($LASTEXITCODE -ne 0) { throw "解压失败（退出码 $LASTEXITCODE）" }
                } else {
                    # Windows 10 before 1803 has no tar.exe. Slower, but there.
                    Expand-Archive -LiteralPath $zip -DestinationPath $scratch -Force
                }

                # Replaced rather than merged: a half-unpacked tree from an
                # earlier attempt would otherwise survive underneath the new one.
                if (Test-Path -LiteralPath $NodeDir) {
                    Remove-Item -LiteralPath $NodeDir -Recurse -Force
                }
                New-Item -ItemType Directory -Force -Path $AppDir | Out-Null
                Move-Item -LiteralPath (Join-Path $scratch $name) -Destination $NodeDir

                $installed = $true
                break
            } catch {
                Say "从 $mirror 获取 Node 失败：$($_.Exception.Message)"
            }
        }

        if (-not $installed) {
            Fail (T "无法下载 Node $NodeVersion。已尝试 nodejs.org 和几个国内镜像，都没有成功，通常是网络或代理的问题。" "Node $NodeVersion could not be downloaded. nodejs.org and several mirrors in China were tried and none worked, which is usually the network or a proxy.")
        }
    } finally {
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
    }

    # Run once before anything is built on it. A Node this Windows cannot run
    # is the same bytes from every mirror, and without this it surfaced as an
    # npm failure and was reported as the network.
    $exe = Join-Path $NodeDir 'node.exe'
    $runs = $false
    try {
        & $exe --version | Out-Null
        $runs = ($LASTEXITCODE -eq 0)
    } catch {}
    if (-not $runs) {
        Fail (T "下载的 Node $NodeVersion 无法在这台电脑上运行，可能是 Windows 版本太旧。" "The downloaded Node $NodeVersion does not run on this computer; Windows may be too old for it.")
    }

    Say "Node 已安装到 $NodeDir"
    return $exe
}

# ---------------------------------------------------------------------- npm --

# npm's own entry point next to `$Exe`, to be run through Node rather than
# through the `npm.cmd` shim: no console window, and no dependency on how the
# machine happens to resolve `npm`.
function Find-Npm([string] $Exe) {
    $cli = Join-Path (Split-Path -Parent $Exe) 'node_modules\npm\bin\npm-cli.js'
    if (Test-Path -LiteralPath $cli) { return $cli }
    return $null
}

# Where `npm install -g` puts things, for a Node whose prefix is the machine's
# own business — the user's `.npmrc` decides, and asking npm is the only way to
# learn it.
#
# Not used for a Node this script installed: `npm prefix -g` there answers with
# whatever the user configured, not with the Node directory beside it. See
# `Get-ManagedPrefix`.
function Get-Prefix([string] $Exe, [string] $Cli) {
    try {
        $printed = & $Exe $Cli prefix -g
        if ($LASTEXITCODE -eq 0 -and $printed) { return ([string] $printed).Trim() }
    } catch {
        # Falls through to the directory npm would have defaulted to anyway.
    }
    return (Split-Path -Parent $Exe)
}

# Where a `-g` install goes for the Node *this script* unpacked: the Node
# directory itself, which is npm's own default on Windows when nothing overrides
# it — and the point is that something usually does.
#
# `npm prefix -g` cannot answer this. It reports the configured prefix, and a
# machine running nvm almost always has one: nvm-for-windows works by pointing
# `C:\Program Files\nodejs` at the version in use, and a `prefix=` in the user's
# `.npmrc` (or one inherited from an earlier Node) sends every global install
# there. Letting npm default meant dsh being installed *by* the Node we just
# unpacked and *into* nvm's tree — a directory nvm repoints on the next
# `nvm use`, so the recorded prefix stopped resolving and the app reported no
# dsh at all. It also paired dsh's native modules (koffi, node-pty) with one
# Node major while leaving them to be loaded by another.
#
# So this is asserted rather than asked. The Node is ours, it is not on anyone's
# PATH, and nothing else has an opinion about what belongs beside it.
function Get-ManagedPrefix([string] $Exe) {
    return (Split-Path -Parent $Exe)
}

# Where a `-g` install for `$Exe` already lives — the reading counterpart of the
# two above, and the one every caller that is not about to install should ask.
#
# A Node this script unpacked answers from `Get-ManagedPrefix`, and every other
# Node from npm. Asking npm for both was a quiet bug in `list` mode: on a machine
# whose `.npmrc` sets a prefix, the app's own Node reported that prefix, found no
# dsh under it, and the panel offered to install a dsh into the one Node that
# already had one.
function Get-NodePrefix([string] $Exe, [string] $Cli) {
    if ($Exe.StartsWith($NodeDir, [StringComparison]::OrdinalIgnoreCase)) {
        return (Get-ManagedPrefix $Exe)
    }
    return (Get-Prefix $Exe $Cli)
}

# Whether a `-g` install into this prefix left a dsh that can be run: the package
# and the shim both. npm takes the shim away before it unpacks the new package
# and puts it back last, so an update cut short leaves a `package.json`, already
# saying the new version, with no `dsh.cmd` beside it. Going by the manifest
# alone offered that wreck as "has dsh", with a button to switch to it and none
# to install over it.
function Test-Dsh([string] $Prefix) {
    if (-not $Prefix) { return $false }
    return (Test-Path -LiteralPath (Join-Path $Prefix "node_modules\$Package\package.json")) -and
        (Test-Path -LiteralPath (Join-Path $Prefix 'dsh.cmd'))
}

# Whether a `-g` install into this prefix put a pnpm there, and whether it was
# ours. Read-only, both of them: the same prefix layout the dsh checks use.
function Test-Pnpm([string] $Prefix) {
    if (-not $Prefix) { return $false }
    return (Test-Path -LiteralPath (Join-Path $Prefix "node_modules\$Pnpm\package.json"))
}

function Test-OwnPnpm([string] $Prefix) {
    if (-not $Prefix) { return $false }
    return (Test-Path -LiteralPath (Join-Path $Prefix $PnpmMark))
}

# What npm resolves `registry` to, which is the user's own `.npmrc` if they have
# one. Empty when npm cannot be asked, which `Sort-Registries` reads as nothing
# configured.
function Get-Registry([string] $Exe, [string] $Cli) {
    try {
        $printed = & $Exe $Cli config get registry
        if ($LASTEXITCODE -eq 0 -and $printed) { return ([string] $printed).Trim() }
    } catch {
        # Same answer as npm printing nothing: race the defaults.
    }
    return ''
}

# What npm said about the install that just failed: its `code`, and the first
# line of detail printed under it. Script scope for the same reason
# `$script:fetched` has it -- the handler that fills them runs inside a pipeline
# and has nowhere else to put an answer.
#
# A failed system call also comes with which one it was and the path it was on,
# each on a line of its own ahead of that detail.
$script:NpmCode = ''
$script:NpmSaid = ''
$script:NpmSyscall = ''
$script:NpmPath = ''

# The `code` values that mean npm reached the registry, read what it serves and
# refused it: a version range nothing published satisfies, a dependency graph
# that cannot be built. Those are verdicts on the package rather than on the
# source, and the sources all serve the same metadata -- what is installed here
# is a dist-tag and never a pinned version, so a mirror still catching up
# resolves the tag to an older release and installs it rather than answering
# ETARGET. Walking the rest of the list buys nothing but the user's time and
# ends in a message about the network, which is the one thing that was working.
#
# `E404` is deliberately not on the list: that one says this registry does not
# have the package at all, which is exactly what another registry can fix.
$ResolutionErrors = @('ETARGET', 'ERESOLVE')

# The `code` values that never reach the registry at all: the tree npm has to
# replace, or the disk under it, said no. Every registry installs into that
# same tree, so the next attempt re-runs the same failing rename -- which is
# how four EBUSY attempts against four different mirrors ended up looking
# like four bad mirrors. Observed here: npm moving
# `dsh-cua-windows\native\bin\win-x64` aside while a `dsh web` still runs
# out of it. `ENOSPC` and `EROFS` are the same kind of answer from the disk.
#
# All this list decides is that another source is no use. What to do about it
# differs from one code to the next; see `Install-Failure`, and `hint` in
# `dsh.rs`. Ask through `Test-LocalFailure`, which knows the exception.
$LocalErrors = @('EBUSY', 'EPERM', 'EACCES', 'ENOSPC', 'EROFS')

# Whether npm was refused a connection rather than a file. A firewall on Windows
# answers `connect EACCES`, the same code a protected directory gives, and that
# one is about the network: another source may well get through.
function Test-ConnectRefused {
    return ($LocalErrors -contains $script:NpmCode) -and ($script:NpmSyscall -eq 'connect')
}

function Test-LocalFailure {
    return ($LocalErrors -contains $script:NpmCode) -and -not (Test-ConnectRefused)
}

# One `npm install -g`, from one registry, into `$Prefix` when one is given and
# npm's own default when it is not. npm's http log is read as it goes: every
# tarball that comes back moves the bar, which is the only progress signal npm
# offers that means anything.
function Invoke-NpmInstall([string] $Exe, [string] $Cli, [string] $Spec, [string] $Prefix, $Source, [double] $From, [double] $To) {
    $arguments = @($Cli, 'install', '-g', '--no-audit', '--no-fund', '--loglevel=http')
    if ($Prefix) { $arguments += "--prefix=$Prefix" }
    if ($Source.Url) { $arguments += "--registry=$($Source.Url)" }
    $arguments += $Spec

    Step (T "正在安装 dsh（$($Source.Label)）…" "Installing dsh ($($Source.Label))…") $From

    # Script scope, and reset here rather than left over: a retry against the
    # next registry starts its count from zero, the same as its bar does.
    $script:resolved = 0
    $script:fetched = 0
    $script:written = 0
    $script:NpmCode = ''
    $script:NpmSaid = ''
    $script:NpmSyscall = ''
    $script:NpmPath = ''

    # Where the package's files land, and how many to expect there: as many as
    # the dsh this replaces, or `$FileCount` if that is more. Guessing high
    # costs a jump at the end; guessing low is the bar standing still, which is
    # what all this is for -- and the guess from the old version is low exactly
    # when it matters, 0.2.0's 27,000 files to 0.2.1's 64,000. On Windows a
    # `-g` install puts `node_modules` straight under the prefix.
    $root = $Prefix
    if (-not $root) { $root = Get-Prefix $Exe $Cli }
    $target = Join-Path (Join-Path $root 'node_modules') $Package
    $expected = [Math]::Max([int] (Count-Files $target), $FileCount)

    $span = $To - $From
    $progress = {
        $done = $ResolveShare * [Math]::Min($script:resolved / $PackageCount, 1) +
            $FetchShare * [Math]::Min($script:fetched / $PackageCount, 1) +
            $WriteShare * [Math]::Min($script:written / $expected, 1)
        Report ([Math]::Min($From + $span * $done, $ProgressCeiling))
    }

    # npm runs a dependency's `install` script through the shell, and the ones
    # that build something spell it `node ...` — resolved off PATH, not from the
    # Node running npm. Both callers start with a PATH that predates this Node:
    # the installer hook runs before anything was unpacked, and the app inherits
    # whatever it was launched with. Without this every package with a build step
    # dies with `node` not found and npm rolls the whole install back.
    $was = $env:Path
    $env:Path = (Split-Path -Parent $Exe) + [IO.Path]::PathSeparator + $env:Path
    try {
        return (Invoke-Watched $Exe $arguments {
                param($line)
                # `fetch GET 200` is a package coming off the network, `cache` one
                # npm already had. Counting both keeps the bar moving on a machine
                # that has installed dsh before — an update, or a reinstall.
                # A `.tgz` is a tarball; anything else is metadata. See
                # `$PackageCount`.
                if ($line -match 'npm http (fetch GET 200|cache) ') {
                    if ($line -match '\.tgz\b') { $script:fetched++ } else { $script:resolved++ }
                    & $progress
                } elseif ($line -match '^npm (?:error|ERR!) code (\S+)') {
                    # npm 10.6 and up spell it `npm error`; everything older
                    # `npm ERR!`. The npm running this is the user's, so both.
                    if (-not $script:NpmCode) { $script:NpmCode = $Matches[1] }
                } elseif ($line -match '^npm (?:error|ERR!) (syscall|path|dest|errno) (.+)$') {
                    # Kept apart from the detail below, which they come before:
                    # taken for it, they left the user reading "syscall rename".
                    if ($Matches[1] -eq 'syscall' -and -not $script:NpmSyscall) { $script:NpmSyscall = $Matches[2].Trim() }
                    if ($Matches[1] -eq 'path' -and -not $script:NpmPath) { $script:NpmPath = $Matches[2].Trim() }
                } elseif ((-not $script:NpmSaid) -and ($line -match '^npm (?:error|ERR!) (.+)$')) {
                    # The first line under the code, which is the one that names
                    # what npm could not find.
                    $script:NpmSaid = $Matches[1].Trim()
                }
            } {
                # Only once the tarballs are coming: before that the directory
                # holds the dsh being replaced, which is not progress. Never
                # backwards, for the moments npm has it moved aside.
                if ($script:fetched) {
                    $count = Count-Files $target
                    if ($count -gt $script:written) { $script:written = $count }
                }
                & $progress
            } $CountEvery)
    } finally {
        $env:Path = $was
    }
}

# Install `Spec` through the fastest registry that works.
#
# `$false` with `$script:NpmCode` set means npm refused the install rather than
# failed to reach anything. `Install-Failure` is what turns that into something
# worth telling the user.
function Install-Package([string] $Exe, [string] $Cli, [string] $Spec, [string] $Prefix, [double] $From, [double] $To) {
    foreach ($source in (Sort-Registries $Exe $Cli $From)) {
        $installed = Invoke-NpmInstall $Exe $Cli $Spec $Prefix $source $From $To
        # An antivirus reading what was just written holds a file for seconds,
        # so a lock gets one more go. Not with a helper holding the tree: that
        # one is not going to let go by itself.
        if ((-not $installed) -and (@('EBUSY', 'EPERM') -contains $script:NpmCode) -and
            (Test-LocalFailure) -and -not (Find-LockHolders $Prefix)) {
            Say "文件可能只是暂时被占用（$($script:NpmCode)），$LockRetrySeconds 秒后用同一个源再试一次。"
            Start-Sleep -Seconds $LockRetrySeconds
            $installed = Invoke-NpmInstall $Exe $Cli $Spec $Prefix $source $From $To
        }
        if ($installed) {
            Say "dsh 安装完成（$($source.Label)）。"
            $script:Winner = $source
            return $true
        }
        # npm read the registry and turned down what it found. See
        # `$ResolutionErrors`: the rest of the list would turn it down the same
        # way, so the walk stops here and the code travels out to be reported.
        if ($ResolutionErrors -contains $script:NpmCode) {
            Say "npm 拒绝了这次安装（$($script:NpmCode)），换一个源也是同样的结果，不再重试。"
            return $false
        }
        # The files are in use, or the disk will not take them. The next
        # source installs into the same tree and fails on the same rename --
        # and it also resets `$script:NpmCode` first, which is how the lock
        # came out reported as "the network or a proxy". Stop here instead.
        if (Test-LocalFailure) {
            Say "这次失败是本机文件被占用或不可写（$($script:NpmCode)），换一个源也是同样的结果，不再重试。"
            return $false
        }
        Say "从 $($source.Label) 安装失败，换下一个源重试。"
    }
    return $false
}

# How long `Install-Package` gives a lock to clear before its one retry.
$LockRetrySeconds = 3

# The source `Install-Package` last succeeded with, for `Install-Pnpm` to reuse.
$script:Winner = $null

# pnpm beside the dsh just installed, from the registry that just served dsh.
#
# dsh forwards plugin installs to pnpm, and the app's `ensure_pnpm` puts one in
# on demand — but on demand is the first launch, under one status line and with
# npm's default registry, where it measured over a minute. Here it is one more
# step on a bar that is already up, through the source this run measured.
#
# Best effort: a failure leaves the machine where it was before this step
# existed, with `ensure_pnpm` still there to install it. Skipped when a pnpm is
# already in the prefix or on PATH — `ensure_pnpm` would accept either.
function Install-Pnpm([string] $Exe, [string] $Cli, [string] $Prefix) {
    if (Test-Pnpm $Prefix) { return }
    # Not our own forwarder in `$BinDir`, which points at this prefix and is
    # there whether or not a pnpm is.
    Sync-Path
    $elsewhere = Get-Command $Pnpm -All -ErrorAction SilentlyContinue |
        Where-Object { $_.Source -and -not $_.Source.StartsWith($BinDir, [StringComparison]::OrdinalIgnoreCase) }
    if ($elsewhere) { return }

    Step (T '正在安装 pnpm（安装插件要用到）…' 'Installing pnpm (plugins install through it)…') $ProgressCeiling
    $arguments = @($Cli, 'install', '-g', '--no-audit', '--no-fund', '--loglevel=error')
    if ($Prefix) { $arguments += "--prefix=$Prefix" }
    if ($script:Winner -and $script:Winner.Url) { $arguments += "--registry=$($script:Winner.Url)" }
    $arguments += $PnpmSpec

    if (-not (Invoke-Native $Exe $arguments $null)) {
        Say (T 'pnpm 没有装上，第一次安装插件时应用会再装一次。' 'pnpm did not install; the app installs it the first time a plugin is installed.')
    } elseif ($Prefix) {
        # See `$PnpmMark`: what lets an uninstall take this pnpm with it.
        Set-Content -LiteralPath (Join-Path $Prefix $PnpmMark) -Value '' -ErrorAction SilentlyContinue
    }
}

# The processes that keep the install tree busy, named for the message below.
#
# A `dsh-cua-windows` helper is the thing observed to hold the tree: the
# shared server it starts runs with its working directory *inside*
# `native\bin\win-x64`, and on Windows a directory that is a running process's
# working directory cannot be renamed -- which is the rename npm does when it
# moves the installed package aside. The helper sits under the prefix of the
# dsh that started it, so this also names the helper of a `dsh web` started
# outside this app, a holder the app cannot stop on its own.
#
# Best effort by design: an empty list only costs the message its PID hint.
function Find-LockHolders([string] $Prefix) {
    if (-not $Prefix) { return @() }
    # nvm-windows' prefix is a link to the version in use, and Node starts the
    # helper by its real path, so both are looked under. With the separator on
    # the end, or `C:\npm` would claim what runs out of `C:\npm-other`.
    $roots = @($Prefix)
    $item = Get-Item -LiteralPath $Prefix -ErrorAction SilentlyContinue
    if ($item -and $item.Target) { $roots += @($item.Target) }
    $roots = @($roots | ForEach-Object { $_.Replace('/', '\').TrimEnd('\') + '\' })
    try {
        return @(Get-CimInstance Win32_Process -Filter "Name='dsh-cua-windows.exe'" -ErrorAction SilentlyContinue |
            Where-Object {
                $exe = $_.ExecutablePath
                $exe -and ($roots | Where-Object { $exe.StartsWith($_, [StringComparison]::OrdinalIgnoreCase) })
            } |
            ForEach-Object { "dsh-cua-windows.exe($($_.ProcessId))" })
    } catch {
        return @()
    }
}

# What to tell the user when `Install-Package` gave up, given what it was trying
# to do -- `$Whose`, a finished sentence.
#
# Every one of these messages used to end in a guess at the network, and that
# guess is wrong every time npm failed on the package rather than on the
# connection: the kind of wrong that sends someone into their proxy settings for
# an afternoon. npm's own verdict replaces it when there is one.
#
# One line and no newlines in it: this ends up behind `::error ` on a single
# line of the script's output, which is how `run` in `dsh.rs` reads it back.
function Install-Failure([string] $Whose, [string] $Prefix = '') {
    if (-not $script:NpmCode) {
        return (T "$Whose 已尝试默认源和 npmmirror、腾讯云、华为云三个镜像，都没有成功，通常是网络或代理的问题。" "$Whose The default registry and the npmmirror, Tencent Cloud and Huawei Cloud mirrors were all tried and none worked, which is usually the network or a proxy.")
    }

    $said = $script:NpmSaid
    if (-not $said) { $said = (T '（npm 没有说明原因）' '(npm gave no reason)') }
    if ($ResolutionErrors -contains $script:NpmCode) {
        return (T "$Whose npm 报错 $($script:NpmCode)：$said 源是通的，装不上的是这个版本本身，换源或改代理都没有用。" "$Whose npm failed with $($script:NpmCode): $said The registry answered; it is this version itself that cannot be installed, so another source or proxy will not help.")
    }
    # Refused a connection, by a firewall as a rule. In npm's words, which is
    # also what `hint` in `dsh.rs` tells this from a protected directory by.
    if (Test-ConnectRefused) {
        return (T "$Whose npm 报错：connect $($script:NpmCode)，连接被系统或防火墙拒绝了，几个源都试过。" "$Whose npm failed with: connect $($script:NpmCode). The connection was refused by the system or a firewall, for every source tried.")
    }
    # A local failure, named as one. Left alone it read as a registry that
    # would not serve the package, which sends the user at mirrors and proxies
    # while the answer is on this machine.
    #
    # Only what happened: what to do about it is `hint`'s, in `dsh.rs`, which
    # puts it under this in the same dialog, and the two saying it separately
    # is how they come to disagree. The helper is worth naming here, being the
    # usual holder and the one a `dsh web` this app did not start leaves behind.
    if (Test-LocalFailure) {
        $what = $said
        if ($script:NpmPath) { $what = "$($script:NpmSyscall) $($script:NpmPath)".Trim() }
        $holders = @(Find-LockHolders $Prefix)
        if ($script:NpmCode -eq 'ENOSPC') {
            $why = (T '磁盘空间不足。' 'The disk is full.')
        } elseif ($script:NpmCode -eq 'EROFS') {
            $why = (T '安装目录所在的磁盘是只读的。' 'The disk the install directory is on is read-only.')
        } elseif ($holders.Count -gt 0) {
            $why = (T "安装目录正被占用，占用它的是：$($holders -join '、')。" "The install directory is in use by $($holders -join ', ').")
        } elseif ($script:NpmCode -eq 'EBUSY') {
            $why = (T '安装目录里的文件正被占用。' 'A file in the install directory is in use.')
        } else {
            $why = (T '系统拒绝了对安装目录的改动。' 'The system refused a change to the install directory.')
        }
        return (T "$Whose npm 报错 $($script:NpmCode)：$what。$why 这是本机的问题，换源没有用。" "$Whose npm failed with $($script:NpmCode): $what. $why This is on this machine, so another source will not help.")
    }
    return (T "$Whose npm 报错 $($script:NpmCode)：$said" "$Whose npm failed with $($script:NpmCode): $said")
}

# --------------------------------------------------------------------- path --

# Nothing here puts anything on the user's PATH any more, and that is
# deliberate.
#
# The app does not need it: `dsh.rs` finds Node and dsh through `bootstrap.json`
# and puts them in front of the PATH it hands the child itself — see
# `search_path` and `apply_path` there. The only thing a PATH entry ever bought
# was a bare `dsh` working in the user's own terminal, and the price was the
# Node directory going on the front of it, shadowing whatever `node`, `npm` and
# `npx` a version manager had put there and letting a shim be paired with a Node
# of a different major version than its native modules were built for.
#
# `Remove-Path` stays, and now has two things to clean up: the entry versions up
# to 0.1.2 added, and the one the interactive chooser briefly added back before
# this. Nothing adds a Node directory any more; `Add-Shims` below adds a
# directory of two forwarders, which is a different thing.

# Rebuild `$env:Path` from the registry. Whatever the installer just did — a Node
# unpacked, a prefix prepended — is on the user's PATH and not on this process's,
# which inherited its environment before any of it happened. The same goes for
# the app, which the installer launches and which then runs this script.
function Sync-Path {
    $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:Path = (@($machine, $user, $env:Path) | Where-Object { $_ }) -join ';'
}

# Tell everything already running that the environment changed. Without it the
# new PATH reaches nothing until the next sign-in — and the app the installer is
# about to launch is one of the things that would miss it.
function Publish-Environment {
    if (-not ('Dsh.Env' -as [type])) {
        Add-Type -Namespace Dsh -Name Env -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Auto)]
public static extern System.IntPtr SendMessageTimeout(System.IntPtr hWnd, uint Msg, System.IntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out System.UIntPtr lpdwResult);
'@ -ErrorAction SilentlyContinue
    }

    try {
        $unused = [UIntPtr]::Zero
        # HWND_BROADCAST, WM_SETTINGCHANGE, SMTO_ABORTIFHUNG, five seconds.
        [Dsh.Env]::SendMessageTimeout([IntPtr] 0xffff, 0x1a, [IntPtr]::Zero, 'Environment', 2, 5000, [ref] $unused) | Out-Null
    } catch {
        # Costs a relogin before the terminal sees the new PATH, nothing more.
    }
}

function Remove-Path([string] $Dir) {
    if (-not $Dir) { return }
    $key = 'HKCU:\Environment'
    # Read as stored, not expanded: `Get-ItemProperty` hands back `%JAVA_HOME%\bin`
    # already resolved, and writing that back pins every such entry to whatever
    # the variable said today.
    $current = (Get-Item -Path $key).GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
    if (-not $current) { return }

    # Compared expanded, which is how the entries this script once wrote were
    # always matched.
    $entries = @($current.Split(';') | Where-Object { $_ -ne '' -and [Environment]::ExpandEnvironmentVariables($_) -ne $Dir })
    if ($entries.Count -eq ($current.Split(';') | Where-Object { $_ -ne '' }).Count) { return }

    Set-ItemProperty -Path $key -Name Path -Value ($entries -join ';') -Type ExpandString
    Publish-Environment
    Say "已把 $Dir 移出 PATH。"
}

# The one entry this script does put on the user's PATH: `$BinDir`, and only
# while the Node in use is the one it unpacked.
#
# Without it a machine that had no Node before this app has a dsh and a pnpm
# that nothing outside the app can run — not a terminal, not another program
# that shells out to `pnpm`. What the note above rules out is the Node
# directory itself going on the PATH, and none of its reasons apply to this
# one: `$BinDir` holds two forwarders, `dsh` and `pnpm`, and no `node`, `npm`
# or `npx` to shadow a version manager with. It is appended to the *end* of
# the user PATH, so a dsh or pnpm the user installs later, anywhere, wins over
# these.
#
# Each forwarder is a `.cmd` for cmd and PowerShell, and an extensionless `sh`
# script for Git Bash. No `.ps1`: PowerShell runs the `.cmd` when there is none,
# and Windows 10's default execution policy would refuse a `.ps1` outright.
# Both find their target relative to themselves, so nothing non-ASCII in the
# user's profile path has to survive a batch file's code page.
$BinDir = Join-Path $AppDir 'bin'
$Forwarded = @('dsh', 'pnpm')

function Add-Path([string] $Dir) {
    $key = 'HKCU:\Environment'
    if (-not (Test-Path -LiteralPath $key)) { New-Item -Path $key -Force | Out-Null }
    $current = (Get-Item -Path $key).GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
    $entries = @()
    if ($current) { $entries = @($current.Split(';') | Where-Object { $_ -ne '' }) }
    foreach ($entry in $entries) {
        if ([Environment]::ExpandEnvironmentVariables($entry).TrimEnd('\') -eq $Dir.TrimEnd('\')) { return }
    }

    Set-ItemProperty -Path $key -Name Path -Value (($entries + $Dir) -join ';') -Type ExpandString
    Publish-Environment
    Say "已把 $Dir 加入 PATH。"
}

function Add-Shims {
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    $ascii = New-Object System.Text.ASCIIEncoding
    foreach ($name in $Forwarded) {
        # `%~dp0` ends in a backslash. No `call`: handing control to npm's shim
        # is the last thing this does, and that way its exit code is this one's.
        # No parentheses in the message — it sits inside an `if` block.
        $cmd = @(
            '@echo off'
            "if not exist `"%~dp0..\node\$name.cmd`" ("
            "  echo $name is not installed in the Node dsh-desktop manages. Open dsh-desktop to set it up. 1>&2"
            '  exit /b 1'
            ')'
            "`"%~dp0..\node\$name.cmd`" %*"
        ) -join "`r`n"
        [IO.File]::WriteAllText((Join-Path $BinDir "$name.cmd"), $cmd + "`r`n", $ascii)

        $sh = @(
            '#!/bin/sh'
            "target=`"`$(dirname `"`$0`")/../node/$name`""
            "if [ ! -f `"`$target`" ]; then"
            "  echo `"$name is not installed in the Node dsh-desktop manages. Open dsh-desktop to set it up.`" >&2"
            '  exit 1'
            'fi'
            "exec `"`$target`" `"`$@`""
        ) -join "`n"
        [IO.File]::WriteAllText((Join-Path $BinDir $name), $sh + "`n", $ascii)
    }
    Add-Path $BinDir
}

function Remove-Shims {
    Remove-Path $BinDir
    Remove-Item -LiteralPath $BinDir -Recurse -Force -ErrorAction SilentlyContinue
}

# Shims for the Node the app now runs, or none: the forwarders only ever point
# into `$NodeDir`, so they are put up when that is the Node chosen and taken
# down when another one is.
function Set-Shims([string] $Exe) {
    if ($Exe -and $Exe.StartsWith($NodeDir, [StringComparison]::OrdinalIgnoreCase)) {
        Add-Shims
    } else {
        Remove-Shims
    }
}

# `link`: put the shims up for a machine that installed our Node before they
# existed. The app runs this once, on the first launch that finds itself on
# that Node with no `$BinDir` — see `link_shims` in `src-tauri/src/dsh.rs`.
function Link-Shims {
    $state = Read-Marker
    $node = [string] $state['nodeExe']
    if (-not $node -or -not (Test-Path -LiteralPath $node)) { return }
    if (-not $node.StartsWith($NodeDir, [StringComparison]::OrdinalIgnoreCase)) { return }
    Add-Shims
}

# -------------------------------------------------------------------- modes --

# Whether the machine can already run dsh, and where from.
#
# The prefix a previous run recorded comes first, because nothing puts it on the
# user's PATH any more — without this a dsh this script installed would be
# invisible to the next run, which would then install it again.
#
# Then the user's own PATH, rebuilt from the registry: a dsh they installed
# themselves sits in npm's default prefix, which npm's own installer put there,
# and a Node unpacked a moment ago is on that PATH but not on this process's.
function Find-Dsh([hashtable] $State) {
    $recorded = [string] $State['prefix']
    if ($recorded) {
        $shim = Join-Path $recorded 'dsh.cmd'
        if (Test-Path -LiteralPath $shim) { return $shim }
    }

    Sync-Path

    $found = Get-Command dsh -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($found) { return $found.Source }
    return $null
}

function Update-All {
    $state = Read-Marker

    # The pair that installed dsh, if it is still there: any npm can write into
    # the prefix it is handed, but this one is known to work on this machine.
    $node = $state['nodeExe']
    $cli = $state['npmCli']
    if (-not ($node -and $cli -and (Test-Path -LiteralPath $node) -and (Test-Path -LiteralPath $cli))) {
        $node = Find-AnyNode
        if (-not $node) { Fail (T '这台机器上找不到 Node，无法更新 dsh。' 'No Node was found on this machine, so dsh cannot be updated.') }
        $cli = Find-Npm $node
        if (-not $cli) { Fail (T "这个 Node 旁边没有 npm（$node）。" "There is no npm beside this Node ($node).") }
        Say "用 $node 更新 dsh。"
    }

    # The prefix the dsh being replaced actually lives in — `-Prefix` from the
    # app, or the one this script installed into. Without one, npm's default,
    # which is only the right answer when it is also where dsh already is.
    $prefix = $Prefix
    if (-not $prefix) { $prefix = [string] $state['prefix'] }

    Step (T '正在更新 dsh…' 'Updating dsh…') 0
    if (-not (Install-Package $node $cli "$Package@$Tag" $prefix 0 $ProgressCeiling)) {
        Fail (Install-Failure (T 'dsh 更新失败。' 'Updating dsh failed.') $prefix)
    }
    Step (T 'dsh 更新完成。' 'dsh updated.') 100
}

# The npm global prefix a dsh lives in, for `npm uninstall -g --prefix` to
# unpick, or `$null` if there is nothing here to point npm at.
#
# The marker's prefix first — that is where this script installed — and then the
# dsh on PATH, whose prefix is read off the layout `npm install -g` leaves on
# Windows: the shim in the prefix, the package under the `node_modules` beside
# it. Anything else is not an npm global install, and npm cannot remove it.
function Find-DshPrefix([hashtable] $State, [string] $Dsh) {
    $manifest = "node_modules\$Package\package.json"

    $recorded = [string] $State['prefix']
    if ($recorded -and (Test-Path -LiteralPath (Join-Path $recorded $manifest))) {
        return $recorded
    }

    # `$Dsh` when the caller already has one, rather than looking twice.
    $dsh = $Dsh
    if (-not $dsh) { $dsh = Find-Dsh $State }
    if ($dsh) {
        $dir = Split-Path -Parent $dsh
        if (Test-Path -LiteralPath (Join-Path $dir $manifest)) { return $dir }
    }

    return $null
}

function Uninstall-All {
    $state = Read-Marker

    # Only what this script installed goes, and that is now true of dsh as well
    # as of Node. It was not: `-RemoveDsh` uninstalled whatever the marker
    # pointed at, so a user who had installed dsh themselves and let this app
    # adopt it was asked one vague question at uninstall time and lost their own
    # global package to it. The prompt could not have told them which case they
    # were in either, because the answer is in the marker and NSIS does not read
    # it.
    #
    # Node was always guarded this way. Node is also a Node program's only way to
    # run, so taking ours away has to take the dsh inside it too — that dsh is
    # ours by definition, it is in our directory.
    $dropNode = $RemoveNode -and ($state['node'] -eq 'managed')
    $dropDsh = ($RemoveDsh -and ($state['dsh'] -eq 'managed')) -or $dropNode

    if ($RemoveNode -and -not $dropNode) {
        Say 'Node 是你自己装的，不会动它。'
    }
    if ($RemoveDsh -and -not $dropDsh) {
        Say 'dsh 是你自己装的，不会动它。要卸载请用：npm uninstall -g @deepseek-ai/dsh'
    }

    # What went wrong, said once at the end rather than stopping at the first:
    # the rest of the cleanup is still worth doing, and the marker keeps what
    # did not go so a later run can try again.
    $failed = $null

    if ($dropDsh) {
        $prefix = Find-DshPrefix $state

        if (-not $prefix) {
            Say '找不到 dsh 装在哪里（不是 npm 全局安装？），跳过卸载 dsh。'
        } elseif ($dropNode -and $prefix.StartsWith($NodeDir, 'OrdinalIgnoreCase')) {
            # It lives inside the directory about to be deleted, and asking npm
            # to walk 33k files first would only be slower.
            Say 'dsh 装在即将删除的 Node 目录里，会随它一起删掉。'
        } else {
            # npm has to unpick its own tree, and it has to be pointed at the
            # prefix holding it rather than at whatever this run would default to.
            $node = $state['nodeExe']
            $cli = $state['npmCli']
            if ($node -and $cli -and (Test-Path -LiteralPath $node) -and (Test-Path -LiteralPath $cli)) {
                Say "正在卸载 dsh（$prefix）…"
                if (-not (Invoke-Native $node @($cli, 'uninstall', '-g', "--prefix=$prefix", '--loglevel=error', $Package) $null)) {
                    $failed = "dsh 没能卸载干净（$prefix）。可能有文件正被占用。"
                }
                # Same rule as `Uninstall-DshFrom`: the pnpm installed for this
                # dsh goes with it where it was ours, and stays where it was the
                # user's.
                if (Test-OwnPnpm $prefix) {
                    Say "正在卸载 pnpm（$prefix）…"
                    Invoke-Native $node @($cli, 'uninstall', '-g', "--prefix=$prefix", '--loglevel=error', $Pnpm) $null | Out-Null
                    Remove-Item -LiteralPath (Join-Path $prefix $PnpmMark) -Force -ErrorAction SilentlyContinue
                }
            } else {
                Say '找不到可用的 npm，跳过卸载 dsh。'
            }
        }
    }

    if ($dropNode) {
        # Only a prefix of ours. After a `switch` the marker's prefix is the
        # user's own npm directory, which their Node's installer put on PATH.
        $prefix = [string] $state['prefix']
        if ($prefix -and $prefix.StartsWith($AppDir, 'OrdinalIgnoreCase')) { Remove-Path $prefix }
        # The Node a `switch` or `install-node` put on PATH. `prefix` is usually
        # the same directory on Windows, but a `switch` records the Node's own
        # directory here and the two are worth taking off independently.
        if ($state['pathEntry']) { Remove-Path $state['pathEntry'] }
        Remove-Shims
        Say '正在删除 Node 和 dsh…'
        Remove-Item -LiteralPath $NodeDir -Recurse -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $NodeDir) {
            Fail "Node 目录没能删干净（$NodeDir）。可能有文件正被占用，可以稍后手动删除。"
        }
        if ($failed) { Fail $failed }
        Remove-Item -LiteralPath $Marker -Force -ErrorAction SilentlyContinue
        return
    }

    if ($failed) { Fail $failed }
    if ($dropDsh) {
        $state.Remove('dsh')
        Write-Marker $state
    }
}

# -------------------------------------------------------------- interactive --
#
# The four modes below are the chooser the app shows when a launch finds no dsh.
# `list` is the only one that does no installing: it walks every Node the machine
# has and prints what it found as one JSON line, for `setup.rs` to turn into a
# panel. The other three act on the choice the user made there.

# The real path of a Node, following the junction nvm-windows puts its "current"
# behind, so the symlink on PATH and the version directory under NVM_HOME are
# recognised as the same Node rather than listed twice in the chooser.
function Resolve-NodeExe([string] $Exe) {
    try {
        $dir = Split-Path -Parent $Exe
        $dirItem = Get-Item -LiteralPath $dir -Force -ErrorAction Stop
        $target = $dirItem.Target
        if ($target) {
            if ($target -is [array]) { $target = $target[0] }
            return Join-Path ([string]$target) (Split-Path -Leaf $Exe)
        }
    } catch {}
    return $Exe
}

# The version managers that keep one directory per Node version, and where.
#
# One list rather than one per caller: `Find-AllNodes` walks these to find the
# Nodes, and `Get-VersionDir` measures a Node against them to work out which
# directory holding it `delete-node` may remove. Two copies of these paths would
# drift, and the way they would drift is a Node listed as nvm's that the delete
# no longer recognises as nvm's.
#
# `Leaf` is where the binary sits inside one version directory — the managers
# disagree about that, which is why the version cannot be counted off the exe's
# path — and `Match` is what a version directory is named there.
function Get-ManagerRoots {
    $roots = New-Object System.Collections.ArrayList

    # nvm-windows keeps every installed version side by side under NVM_HOME.
    $nvmHome = $env:NVM_HOME
    if (-not $nvmHome) {
        try { $nvmHome = (Get-ItemProperty -Path 'HKCU:\Environment' -Name NVM_HOME -ErrorAction SilentlyContinue).NVM_HOME } catch {}
    }
    if ($nvmHome) {
        [void]$roots.Add(([pscustomobject]@{ Root = $nvmHome; Source = 'nvm'; Leaf = 'node.exe'; Match = 'v*' }))
    }

    # fnm stores each version under its data directory.
    [void]$roots.Add(([pscustomobject]@{
                Root = (Join-Path $env:LOCALAPPDATA 'fnm\node-versions')
                Source = 'fnm'; Leaf = 'installation\node.exe'; Match = '*'
            }))

    # volta keeps Node images under its tools directory.
    [void]$roots.Add(([pscustomobject]@{
                Root = (Join-Path $env:LOCALAPPDATA 'Volta\tools\image\node')
                Source = 'volta'; Leaf = 'node.exe'; Match = '*'
            }))

    return @($roots | Where-Object { $_.Root -and (Test-Path -LiteralPath $_.Root) })
}

# The directory one version manager keeps one version of Node in — which is the
# whole of what `delete-node` is allowed to delete — or `$null` for a Node that
# is not one of theirs.
#
# Measured against `Get-ManagerRoots` rather than counted off the exe's path:
# nvm puts `node.exe` in the version directory itself and fnm puts it a level
# down in `installation`, so there is no fixed number of `..`s that is right for
# both. The rule that does hold is that the version is the first segment under
# the manager's own root.
#
# `$null` for everything else, and that is most of the list: the official
# installer's Node, a system package's, a PATH entry of unknown provenance and
# scoop's `current` junction all belong to something that should be asked to
# remove them. A reparse point is refused too — a manager's "current" symlink
# can sit inside its own root, and deleting that is deleting the switch rather
# than a version.
function Get-VersionDir([string] $Exe) {
    if (-not $Exe) { return $null }
    try { $full = [IO.Path]::GetFullPath($Exe) } catch { return $null }

    foreach ($manager in Get-ManagerRoots) {
        try { $root = [IO.Path]::GetFullPath($manager.Root).TrimEnd('\') } catch { continue }
        if (-not $full.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) { continue }

        $rest = $full.Substring($root.Length + 1)
        $first = $rest.Split('\')[0]
        # The exe sitting straight in the root is not a version directory; there
        # is nothing between it and the manager itself to delete.
        if (-not $first -or $rest -eq $first) { continue }

        $dir = Join-Path $root $first
        try {
            $item = Get-Item -LiteralPath $dir -Force -ErrorAction Stop
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $null }
        } catch {
            return $null
        }
        return $dir
    }

    return $null
}

# Every Node on the machine, each tagged with where it was found. The list is
# deliberately wide: a machine that switched version managers leaves the old
# one's Nodes behind, and the one the user wants may be any of them.
function Find-AllNodes {
    $raw = New-Object System.Collections.ArrayList

    [void]$raw.Add(([pscustomobject]@{ Exe = (Join-Path $NodeDir 'node.exe'); Source = 'managed' }))

    Sync-Path
    foreach ($dir in ($env:Path -split ';')) {
        if (-not $dir) { continue }
        [void]$raw.Add(([pscustomobject]@{ Exe = (Join-Path $dir 'node.exe'); Source = 'path' }))
    }

    # nvm, fnm and volta, each from its own root; see `Get-ManagerRoots`.
    foreach ($manager in Get-ManagerRoots) {
        Get-ChildItem -LiteralPath $manager.Root -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -like $manager.Match } | ForEach-Object {
                [void]$raw.Add(([pscustomobject]@{
                            Exe = (Join-Path $_.FullName $manager.Leaf)
                            Source = $manager.Source
                        }))
            }
    }

    # scoop: nodejs, nodejs-lts, and the odd -beta, each under apps\<name>\current.
    $scoop = $env:SCOOP
    if (-not $scoop) { $scoop = Join-Path $env:USERPROFILE 'scoop' }
    $scoopApps = Join-Path $scoop 'apps'
    if (Test-Path -LiteralPath $scoopApps) {
        Get-ChildItem -LiteralPath $scoopApps -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -like 'nodejs*' } | ForEach-Object {
                [void]$raw.Add(([pscustomobject]@{ Exe = (Join-Path $_.FullName 'current\node.exe'); Source = 'scoop' }))
            }
    }

    # The official installer's two homes, and a per-user install.
    foreach ($base in @(
            'C:\Program Files\nodejs'
            'C:\Program Files (x86)\nodejs'
            (Join-Path $env:LOCALAPPDATA 'Programs\nodejs')
        )) {
        [void]$raw.Add(([pscustomobject]@{ Exe = (Join-Path $base 'node.exe'); Source = 'installer' }))
    }

    # Deduplicate by the resolved path: nvm's current symlink, the PATH entry,
    # and the version directory itself can all reach the same `node.exe`, and a
    # chooser that offers the same thing twice is one the user has to reason
    # past. The displayed path stays as-found; only the key is resolved.
    $seen = @{}
    $unique = New-Object System.Collections.ArrayList
    foreach ($c in $raw) {
        if (-not $c.Exe) { continue }
        if (-not (Test-Path -LiteralPath $c.Exe)) { continue }
        $real = Resolve-NodeExe $c.Exe
        $key = $real.ToLowerInvariant()
        if ($seen.ContainsKey($key)) { continue }
        $seen[$key] = $true
        [void]$unique.Add(([pscustomobject]@{ Exe = $c.Exe; Source = $c.Source }))
    }

    return $unique
}

# One Node's worth of what the chooser needs to show and to decide: its version,
# whether dsh can run on it, where a `-g` install would land, and whether dsh is
# already there. Printed as one JSON line; see `enumerate` in `setup.rs`.
function List-Nodes {
    [Console]::OutputEncoding = [Text.Encoding]::UTF8
    $nodes = Find-AllNodes
    $out = New-Object System.Collections.ArrayList

    foreach ($n in $nodes) {
        $version = Get-NodeVersion $n.Exe
        if (-not $version) { continue }

        $meets = $false
        try { $meets = ([version]$version) -ge $NodeMinimum } catch {}

        $cli = Find-Npm $n.Exe
        $prefix = $null
        $hasDsh = $false
        $dshVersion = $null
        if ($cli) {
            try { $prefix = Get-NodePrefix $n.Exe $cli } catch { $prefix = $null }
            if ($prefix) {
                $manifest = Join-Path $prefix "node_modules\$Package\package.json"
                if (Test-Dsh $prefix) {
                    $hasDsh = $true
                    try {
                        $m = Get-Content -LiteralPath $manifest -Raw -Encoding UTF8 | ConvertFrom-Json
                        $dshVersion = $m.version
                    } catch {}
                }
            }
        }

        [void]$out.Add(([pscustomobject]@{
                path         = $n.Exe
                version      = $version
                meetsMinimum = [bool]$meets
                prefix       = $prefix
                hasDsh       = [bool]$hasDsh
                dshVersion   = $dshVersion
                source       = $n.Source
                # What `delete-node` would remove, for the panel to put in front
                # of the user before they agree to it — and `$null` for the Nodes
                # it will not touch, which is how the panel knows not to offer.
                removable    = (Get-VersionDir $n.Exe)
                hasPnpm      = [bool](Test-Pnpm $prefix)
                pnpmOurs     = [bool](Test-OwnPnpm $prefix)
            }))
    }

    if ($out.Count -eq 0) {
        Write-Output '[]'
        return
    }
    $json = $out | ConvertTo-Json -Compress -Depth 5
    if ($out.Count -eq 1) { $json = '[' + $json + ']' }
    Write-Output $json
}

# Adopt a Node that already has dsh: nothing to download, nothing installed,
# just a marker recording which one so the app can find it.
#
# The marker is a fallback, not an override. If the Node the user picked is the
# one their version manager currently points at, the app finds its dsh on PATH
# and never reads this; the marker is what makes a Node they picked but have not
# switched to reachable at all. See `search_path` in `dsh.rs`.
function Switch-Node {
    if (-not $NodeExe) { Fail (T 'switch 需要 -NodeExe。' 'switch needs -NodeExe.') }
    if (-not (Test-Path -LiteralPath $NodeExe)) { Fail (T "找不到指定的 Node：$NodeExe" "The chosen Node is not there: $NodeExe") }

    # The floor, checked here and not only in the panel that offered the button.
    # A dsh already installed into a Node below it still cannot run: dsh's direct
    # dependency commander@15 declares `>=22.12.0`, and its native modules (koffi,
    # node-pty) are built against one Node ABI. Adopting such a Node would write a
    # marker the app then boots from, and the failure would surface as a dsh that
    # will not start rather than as the version problem it is.
    if (-not (Test-NodeVersion $NodeExe)) {
        Fail (T "这个 Node 的版本低于 dsh 需要的 $NodeMinimum，无法用它运行 dsh。" "This Node is older than the $NodeMinimum dsh needs, so it cannot run dsh.")
    }

    $cli = Find-Npm $NodeExe
    if (-not $cli) { Fail (T "这个 Node 旁边没有 npm（$NodeExe）。" "There is no npm beside this Node ($NodeExe).") }
    $prefix = Get-NodePrefix $NodeExe $cli
    $manifest = Join-Path $prefix "node_modules\$Package\package.json"
    if (-not (Test-Path -LiteralPath $manifest)) {
        Fail (T "这个 Node 里没有安装 dsh（$prefix），无法直接切换。" "This Node has no dsh installed ($prefix), so there is nothing to switch to.")
    }
    if (-not (Test-Dsh $prefix)) {
        Fail (T "这个 Node 里的 dsh 不完整（$prefix），多半是上次安装或更新中途被打断了，请重新安装 dsh。" "The dsh in this Node is incomplete ($prefix), most likely because an install or update was interrupted. Install dsh again.")
    }

    $state = Read-Marker
    $nodeDir = Split-Path -Parent $NodeExe

    # Nothing goes onto the user's PATH — see the note above `Remove-Path`. What
    # is left is taking off the entry an earlier version of this mode put there,
    # which on Windows never worked anyway: the user PATH is searched after the
    # machine PATH, so the entry sat behind nvm-for-windows' own symlink and the
    # terminal went on resolving `node` exactly as before.
    Remove-Path ([string]$state['pathEntry'])
    $state.Remove('pathEntry')

    $state['nodeExe'] = $NodeExe
    $state['npmCli'] = $cli
    $state['prefix'] = $prefix
    # Whatever the marker said before was about the dsh being switched away from.
    # The one switched to is ours only if it sits in our own directory.
    if ($prefix.StartsWith($AppDir, 'OrdinalIgnoreCase')) { $state['dsh'] = 'managed' } else { $state['dsh'] = 'system' }
    if (-not $state.ContainsKey('node')) { $state['node'] = 'system' }
    Write-Marker $state
    Set-Shims $NodeExe

    Say "应用会使用 $nodeDir 里的 Node 和 dsh。"
    Say "终端里用的还是你的版本管理器当前指定的那个 Node，本应用不会去改它。"
}

# `npm install -g @deepseek-ai/dsh` into a Node the user picked, and record it in
# the marker. The mirror racing and progress reporting are the existing
# `Install-Package`'s; this is only the framing around it.
#
# Nothing is made "active" beyond that: the user's PATH is not written, so if
# this is the Node their version manager already points at, the app and their
# terminal now share one dsh, and if it is not, the marker is what lets the app
# reach it anyway.
function Install-DshInto {
    if (-not $NodeExe) { Fail (T 'install-dsh 需要 -NodeExe。' 'install-dsh needs -NodeExe.') }
    if (-not (Test-Path -LiteralPath $NodeExe)) { Fail (T "找不到指定的 Node：$NodeExe" "The chosen Node is not there: $NodeExe") }

    # The floor, checked here and not only in the panel that offered the button.
    # A dsh already installed into a Node below it still cannot run: dsh's direct
    # dependency commander@15 declares `>=22.12.0`, and its native modules (koffi,
    # node-pty) are built against one Node ABI. Adopting such a Node would write a
    # marker the app then boots from, and the failure would surface as a dsh that
    # will not start rather than as the version problem it is.
    if (-not (Test-NodeVersion $NodeExe)) {
        Fail (T "这个 Node 的版本低于 dsh 需要的 $NodeMinimum，无法用它运行 dsh。" "This Node is older than the $NodeMinimum dsh needs, so it cannot run dsh.")
    }

    $cli = Find-Npm $NodeExe
    if (-not $cli) { Fail (T "这个 Node 旁边没有 npm（$NodeExe），无法安装 dsh。" "There is no npm beside this Node ($NodeExe), so dsh cannot be installed into it.") }
    $prefix = Get-NodePrefix $NodeExe $cli

    $state = Read-Marker
    $state['nodeExe'] = $NodeExe
    $state['npmCli'] = $cli
    if (-not $state.ContainsKey('node')) { $state['node'] = 'system' }
    Write-Marker $state

    Step (T '正在下载 dsh，约 185 MB，请耐心等待…' 'Downloading dsh, about 185 MB. This takes a while…') 0
    if (-not (Install-Package $NodeExe $cli "$Package@$Tag" $prefix 0 $ProgressCeiling)) {
        Fail (Install-Failure (T 'dsh 下载失败。' 'Downloading dsh failed.') $prefix)
    }

    Remove-Path ([string]$state['pathEntry'])
    $state.Remove('pathEntry')

    $state['dsh'] = 'managed'
    $state['prefix'] = $prefix
    Write-Marker $state
    Install-Pnpm $NodeExe $cli $prefix
    Set-Shims $NodeExe
    Step (T 'dsh 安装完成。' 'dsh is installed.') 100
}

# The no-Node-at-all case: download one of ours, then install dsh into it. This
# is what `install` mode does once it has decided a Node has to be installed;
# split out so the chooser's "install a fresh Node" button is explicit about not
# reusing anything it found.
function Install-NodeAndDsh {
    $state = Read-Marker

    # A previous switch's PATH entry points at a Node the user is replacing in
    # their mind with our own. Nothing adds one any more; this takes off what an
    # earlier version left.
    Remove-Path ([string]$state['pathEntry'])
    $state.Remove('pathEntry')

    Say "没有可用的 Node，正在为你安装 Node $NodeVersion。"
    $node = Install-Node
    $cli = Find-Npm $node
    if (-not $cli) { Fail (T "这个 Node 旁边没有 npm（$node）。" "There is no npm beside this Node ($node).") }

    $state['nodeExe'] = $node
    $state['npmCli'] = $cli
    $state['node'] = 'managed'
    Write-Marker $state

    # `Get-ManagedPrefix`, not `Get-Prefix`: this Node is one we just unpacked,
    # and `npm prefix -g` there answers with whatever the user's `.npmrc` says —
    # on a machine running nvm that is nvm's own tree, so dsh would be installed
    # *by* our Node and *into* theirs. See the note above `Get-ManagedPrefix`.
    $prefix = Get-ManagedPrefix $node
    Step (T '正在下载 dsh，约 185 MB，请耐心等待…' 'Downloading dsh, about 185 MB. This takes a while…') 36
    if (-not (Install-Package $node $cli "$Package@$Tag" $prefix 36 $ProgressCeiling)) {
        Fail (Install-Failure (T 'dsh 下载失败。' 'Downloading dsh failed.') $prefix)
    }

    $state['dsh'] = 'managed'
    $state['prefix'] = $prefix
    Write-Marker $state
    Install-Pnpm $node $cli $prefix
    Add-Shims
    Step (T 'dsh 安装完成。' 'dsh is installed.') 100
}

# Take dsh out of one Node the user named, and nothing else.
#
# `uninstall -RemoveDsh` cannot do this. It reads the marker, so the only dsh it
# can reach is the one the app recorded; a machine can have one in every Node it
# has, and the panel lists them all.
function Uninstall-DshFrom {
    if (-not $NodeExe) { Fail (T 'uninstall-dsh 需要 -NodeExe。' 'uninstall-dsh needs -NodeExe.') }
    if (-not (Test-Path -LiteralPath $NodeExe)) { Fail (T "找不到指定的 Node：$NodeExe" "The chosen Node is not there: $NodeExe") }

    $cli = Find-Npm $NodeExe
    if (-not $cli) { Fail (T "这个 Node 旁边没有 npm（$NodeExe）。" "There is no npm beside this Node ($NodeExe).") }
    $prefix = Get-NodePrefix $NodeExe $cli

    $manifest = Join-Path $prefix "node_modules\$Package\package.json"
    if (-not (Test-Path -LiteralPath $manifest)) {
        Fail (T "这个 Node 里没有安装 dsh（$prefix）。" "This Node has no dsh installed ($prefix).")
    }

    Step (T "正在卸载 dsh（$prefix）…" "Uninstalling dsh ($prefix)…") 0
    if (-not (Invoke-Native $NodeExe @($cli, 'uninstall', '-g', "--prefix=$prefix", '--loglevel=error', $Package) $null)) {
        Fail (T "dsh 没能卸载干净（$prefix）。可能有文件正被占用，关掉正在使用它的程序后再试。" "dsh could not be fully uninstalled ($prefix). A file may be in use; close whatever is using it and try again.")
    }

    # And the pnpm that came with it, where that pnpm is ours. Nothing else in
    # this prefix wants one: it is here because dsh forwards plugin installs to
    # it, and dsh has just gone. A pnpm the user installed themselves has no
    # marker file and is left exactly where it is — the same rule `Uninstall-All`
    # applies to a dsh the app merely adopted.
    if (Test-OwnPnpm $prefix) {
        Step (T "正在卸载 pnpm（$prefix）…" "Uninstalling pnpm ($prefix)…") 60
        Invoke-Native $NodeExe @($cli, 'uninstall', '-g', "--prefix=$prefix", '--loglevel=error', $Pnpm) $null | Out-Null
        Remove-Item -LiteralPath (Join-Path $prefix $PnpmMark) -Force -ErrorAction SilentlyContinue
    }

    # A marker pointing at the dsh just removed describes nothing. Cleared rather
    # than left for `search_path` to fall back onto and find a gap.
    $state = Read-Marker
    if ([string]$state['prefix'] -eq $prefix) {
        $state.Remove('prefix')
        $state.Remove('dsh')
        Write-Marker $state
    }
    Step (T 'dsh 已卸载。' 'dsh is uninstalled.') 100
}

# Delete the Node this script unpacked, and the dsh inside it.
#
# Only ever ours. `$NodeDir` is a directory this script created and nothing else
# writes to; a Node the machine already had is not this app's to remove, from
# this mode or any other.
function Remove-ManagedNode {
    if (-not (Test-Path -LiteralPath $NodeDir)) {
        Fail (T '本应用没有安装过 Node。' 'This app has not installed a Node.')
    }

    Step (T '正在删除应用安装的 Node 和 dsh…' 'Deleting the Node and dsh the app installed…') 0
    Remove-Item -LiteralPath $NodeDir -Recurse -Force -ErrorAction SilentlyContinue
    # Whichever Node the marker names, the forwarders only ever pointed here.
    Remove-Shims

    # The marker is only wiped when it was describing the Node that just went.
    # A user who has since moved onto a Node of their own keeps their answer.
    $state = Read-Marker
    if (([string]$state['nodeExe']).StartsWith($NodeDir, [StringComparison]::OrdinalIgnoreCase)) {
        # The fallback prefix `tool_prefix` writes into is ours too, and it only
        # exists because this Node needed somewhere writable.
        Remove-Item -LiteralPath (Join-Path $AppDir 'npm') -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Path ([string]$state['pathEntry'])
        Remove-Item -LiteralPath $Marker -Force -ErrorAction SilentlyContinue
    }
    Step (T '已删除。' 'Deleted.') 100
}

# Delete one version a version manager installed, and whatever is inside it —
# the dsh in it included, which is why the panel says so before asking.
#
# Narrow on purpose. `Get-VersionDir` is the whole of the policy: a directory one
# manager keeps one version in, and nothing else. The Node the official installer
# put in `Program Files` is not deleted by removing its directory — that is an
# MSI's job, and doing it by hand leaves the machine believing Node is still
# installed — so that one, a system package's Node, and a PATH entry this script
# cannot place all answer `$null` here and get no button in the panel.
#
# Nothing checks whether the version being deleted is the one the app is running
# with, because the panel does: the row the app is using draws no delete button.
# The check that does belong here is the one below — that this is not the Node
# this script unpacked, which has a mode of its own that also clears the marker
# and the PATH entry that came with it.
function Remove-Node {
    if (-not $NodeExe) { Fail (T 'delete-node 需要 -NodeExe。' 'delete-node needs -NodeExe.') }
    if ($NodeExe.StartsWith($NodeDir, [StringComparison]::OrdinalIgnoreCase)) {
        Fail (T '这是本应用自己装的 Node，请用“删除应用装的 Node”。' 'This is the Node the app installed; use "Delete the app''s Node" instead.')
    }

    $dir = Get-VersionDir $NodeExe
    if (-not $dir) {
        Fail (T "这个 Node 不是 nvm/fnm/volta 装的，应用不会删它：$NodeExe" "This Node was not installed by nvm, fnm or Volta, so the app will not delete it: $NodeExe")
    }
    if (-not (Test-Path -LiteralPath $dir)) { Fail (T "这个 Node 已经不在了：$dir" "This Node is already gone: $dir") }

    Step (T "正在删除 $dir…" "Deleting $dir…") 0
    try {
        Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction Stop
    } catch {
        Fail (T "删除失败：$($_.Exception.Message)" "Deleting failed: $($_.Exception.Message)")
    }

    # A marker pointing into the directory that just went describes nothing. It
    # is cleared rather than left for `search_path` to fall back onto and find a
    # gap — and the app then asks which Node to use, which is the right question.
    $state = Read-Marker
    if (([string]$state['nodeExe']).StartsWith($dir, [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $Marker -Force -ErrorAction SilentlyContinue
    }
    Step (T '已删除。' 'Deleted.') 100
}

# Take the app's own plugin back out of the user's dsh profile.
#
# The app ships a dsh plugin inside itself. Current builds copy it to
# `$DSH_HOME\.dsh-desktop\bundled\plugin` first and install from there — see
# `stage_bundled` in `src-tauri/src/plugins.rs` — so the profile records
# `"dsh-desktop-signal": "link:…\.dsh-desktop\bundled\plugin"` and that target
# survives the app being uninstalled or moved. Uninstalling the app therefore
# leaves a still-valid local package behind, which this mode does not touch.
#
# What it *does* clean up is the older scheme: installs that linked straight
# into `$INSTDIR\resources\plugin`. Uninstalling those deletes the far end of
# the junction. The near end is the user's own profile and they keep it — the
# uninstaller says so, and its prompt defaults to keeping it. Left behind, it
# costs them two things:
#
#   * dsh still lists the plugin in `dsh.profile.bundles`, so every later `dsh
#     web` tries to activate a layer whose files are gone, and says so loudly.
#   * A dangling junction under `nodeLinker: hoisted` is a wall pnpm cannot get
#     past: with its target gone it is no longer a directory, so pnpm clears it
#     the way it clears a file, and that call refuses a directory link with
#     ERROR_ACCESS_DENIED. Every later `dsh plugin add` then fails on that entry
#     forever. See `repair` in `src-tauri/src/plugins.rs`, where the same
#     failure is documented from the other side.
#
# So: the junction, then the two registrations that name it — but only when
# the far end is already gone.
#
# Done here rather than by handing the job to `dsh plugin remove`, which is what
# does it while the app is installed. That path needs a working Node, dsh and
# pnpm, runs pnpm against a profile whose junction is already dangling — the
# wall above — and can reach the network. An uninstaller gets none of those
# guarantees and cannot afford the wait. This needs nothing but the filesystem.
#
# **Only ever a link with nothing at the other end.** That is exactly the harm
# and it is a complete test for it: a developer working on the plugin installs
# it as a link to their own checkout (`dsh plugin add -w ./plugin`), and their
# checkout is still there when the app goes, so this leaves them alone without
# having to compare any paths. The same rule now also protects a current
# install's link into `$DSH_HOME`, whose target is still there.
function Remove-BundledPlugin {
    # `$DSH_HOME` is dsh's own variable. Worked out the way dsh works it out,
    # which is the way `profile_dir` in `src-tauri/src/plugins.rs` does.
    $dshHome = $env:DSH_HOME
    if (-not $dshHome) { $dshHome = Join-Path $env:USERPROFILE '.dsh' }
    $profileDir = Join-Path (Join-Path $dshHome 'profiles') 'web'

    $manifestPath = Join-Path $profileDir 'package.json'
    $linkPath = Join-Path (Join-Path $profileDir 'node_modules') $SignalPlugin

    # Nothing was ever installed here. Not worth a word: this runs on every
    # uninstall, including the many that never had a dsh profile at all.
    if (-not (Test-Path -LiteralPath $manifestPath)) {
        return
    }

    $link = Get-Item -LiteralPath $linkPath -Force -ErrorAction SilentlyContinue
    if (-not $link) {
        return
    }

    # A reparse point whose target still resolves is somebody else's — the
    # developer case above — and so is a real directory that is not a link at
    # all.
    #
    # The question has to be put to the target rather than to the link.
    # `Test-Path` on a junction answers True however dead the far end is, and so
    # does `[IO.Directory]::Exists`: both end at `GetFileAttributesW`, which
    # reports the link's own attributes and never follows it. Measured on
    # Windows 11 against a junction whose target had just been deleted — both
    # said True, and only enumerating the directory threw. (Rust's
    # `Path::exists` does not share this: it follows, so the check in `clear` in
    # `plugins.rs` is right as written and is not the model for this one.)
    $isLink = ($link.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0
    # `Target` is a `String[]` in Windows PowerShell 5.1, not a string.
    $target = if ($isLink) { @($link.Target)[0] } else { $null }
    if (-not ($isLink -and $target -and -not (Test-Path -LiteralPath $target))) {
        return
    }

    Say '正在从 dsh 配置中移除本应用的「会话信号」插件…'

    # A directory link goes through RemoveDirectoryW and a file link through
    # DeleteFileW, and each refuses the other. Both are tried rather than asked
    # about, for the reason `unlink` in `plugins.rs` tries both.
    try {
        [IO.Directory]::Delete($linkPath, $false)
    } catch {
        try {
            [IO.File]::Delete($linkPath)
        } catch {
            Say "无法删除 $linkPath，dsh 的插件安装可能会因此失败。手动删掉这个目录即可。"
            return
        }
    }

    # The two registrations, both of which have to go: `dependencies` is what
    # pnpm re-resolves on the next install, and `dsh.profile.bundles` is what
    # dsh tries to activate on the next launch. See the appendix on the loading
    # contract in `docs/notifications.md`.
    try {
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json

        if ($manifest.dependencies) {
            $manifest.dependencies.PSObject.Properties.Remove($SignalPlugin)
        }

        $bundles = $manifest.dsh.profile.bundles
        if ($bundles) {
            $manifest.dsh.profile.bundles = @($bundles | Where-Object { $_ -ne $SignalPlugin })
        }

        # `-Depth` because the default of 2 would flatten everything below
        # `dsh.profile` into type names. No BOM: this file is dsh's and every
        # other writer of it is a JSON tool.
        $json = $manifest | ConvertTo-Json -Depth 100
        [IO.File]::WriteAllText($manifestPath, $json, (New-Object Text.UTF8Encoding $false))
        Say '已移除。'
    } catch {
        Say "无法改写 $manifestPath：$($_.Exception.Message)"
        Say "dsh 里可以自己移除：dsh plugin --profile web remove $SignalPlugin"
    }
}

switch ($Mode) {
    'update' { Update-All }
    'uninstall' { Uninstall-All }
    'unlink-plugin' { Remove-BundledPlugin }
    'list' { List-Nodes }
    'switch' { Switch-Node }
    'install-dsh' { Install-DshInto }
    'install-node' { Install-NodeAndDsh }
    'uninstall-dsh' { Uninstall-DshFrom }
    'remove-node' { Remove-ManagedNode }
    'delete-node' { Remove-Node }
    'link' { Link-Shims }
}

exit 0
