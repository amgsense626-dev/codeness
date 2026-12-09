<#
.SYNOPSIS
Run Cargo with bounded storage below E:\claudex, or inspect/clean its scratch.
.EXAMPLE
    scripts\workspace.ps1 run check --locked --all-features --bin codeness
.EXAMPLE
    scripts\workspace.ps1 clean -WhatIf
#>
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
# Keep the script entry point free of advanced parameter binding: PowerShell
# otherwise consumes Cargo's bare `--` and common-parameter spellings like -E.
# Only wrapper options BEFORE the Cargo command are interpreted here.
$rawArguments = [Collections.Generic.List[string]]::new()
foreach ($argument in $args) {
    foreach ($value in @($argument)) { $rawArguments.Add([string]$value) }
}
$Action = 'status'
$MinimumFreeGB = 15
$ScratchAgeDays = 2
$Interactive = $false
$workspaceWhatIf = $false
$CleanCargoTarget = $false
$PreserveScratch = $false
$script:skipCargoFreeSpaceGuard = $false
$actionSeen = $false
$argumentIndex = 0
while ($argumentIndex -lt $rawArguments.Count) {
    $token = $rawArguments[$argumentIndex]
    if ($token -eq '-Action') {
        $argumentIndex++
        if ($actionSeen -or $argumentIndex -ge $rawArguments.Count -or $rawArguments[$argumentIndex] -notin @('run', 'status', 'clean')) {
            throw '-Action requires run, status, or clean exactly once'
        }
        $Action = $rawArguments[$argumentIndex]; $actionSeen = $true
    }
    elseif (-not $actionSeen -and $token -in @('run', 'status', 'clean')) {
        $Action = $token; $actionSeen = $true
    }
    elseif ($token -eq '-Interactive') { $Interactive = $true }
    elseif ($token -eq '-WhatIf') { $workspaceWhatIf = $true }
    elseif ($token -eq '-PreserveScratch') { $PreserveScratch = $true }
    elseif ($token -eq '-CargoTarget' -and $Action -eq 'clean') { $CleanCargoTarget = $true }
    elseif ($token -in @('-MinimumFreeGB', '-ScratchAgeDays')) {
        $argumentIndex++
        $number = 0
        if ($argumentIndex -ge $rawArguments.Count -or -not [int]::TryParse($rawArguments[$argumentIndex], [ref]$number)) {
            throw "$token requires an integer"
        }
        if ($token -eq '-MinimumFreeGB') {
            if ($number -lt 1 -or $number -gt 1024) { throw '-MinimumFreeGB must be between 1 and 1024' }
            $MinimumFreeGB = $number
        }
        else {
            if ($number -lt 1 -or $number -gt 365) { throw '-ScratchAgeDays must be between 1 and 365' }
            $ScratchAgeDays = $number
        }
    }
    elseif ($token -eq '-CargoArguments' -and $Action -eq 'run') { $argumentIndex++; break }
    elseif ($Action -eq 'run' -and $actionSeen) { break }
    else { throw "Unknown workspace argument: $token" }
    $argumentIndex++
}
$CargoArguments = @($rawArguments | Select-Object -Skip $argumentIndex)
$storageRoot = 'E:\claudex'
$repoRoot = Split-Path -Parent $PSScriptRoot

function Assert-StoragePath([string]$Path) {
    $full = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $root = [IO.Path]::GetFullPath($storageRoot).TrimEnd('\')
    if ($full -ne $root -and -not $full.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Storage path escapes $root`: $full"
    }
    $ancestor = $full
    while ($ancestor.Length -ge $root.Length) {
        $item = $null
        try { $item = Get-Item -LiteralPath $ancestor -Force -ErrorAction Stop }
        catch [System.Management.Automation.ItemNotFoundException] { }
        if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Storage path contains a reparse point: $ancestor"
        }
        if ($ancestor -eq $root) { break }
        $ancestor = Split-Path -Parent $ancestor
    }
    return $full
}

$repoRoot = Assert-StoragePath $repoRoot
$targetDir = Assert-StoragePath (Join-Path $repoRoot 'target')
$cargoDir = Assert-StoragePath (Join-Path $storageRoot 'cargo-home')
# Repository-aware fixtures must start outside every checkout. Keep a stable
# private scratch namespace per checkout so retention never sweeps a sibling's
# temporary files, and leave the old target/workspace-temp evidence untouched.
$checkoutHasher = [Security.Cryptography.SHA256]::Create()
try {
    $checkoutKey = [BitConverter]::ToString($checkoutHasher.ComputeHash([Text.Encoding]::UTF8.GetBytes($repoRoot.ToLowerInvariant()))).Replace('-', '').Substring(0, 16).ToLowerInvariant()
}
finally { $checkoutHasher.Dispose() }
$scratchDir = Assert-StoragePath (Join-Path (Join-Path $storageRoot 'workspace-temp') $checkoutKey)
$controlDir = Assert-StoragePath (Join-Path $storageRoot 'workspace-control')

function Assert-OutsideRepository([string]$Path) {
    $ancestor = [IO.Path]::GetFullPath($Path)
    while (-not [string]::IsNullOrEmpty($ancestor)) {
        $marker = Join-Path $ancestor '.git'
        try {
            $null = Get-Item -LiteralPath $marker -Force -ErrorAction Stop
            throw "Temporary storage must be outside repositories: $Path (ancestor $marker)"
        }
        catch [System.Management.Automation.ItemNotFoundException] { }
        $ancestor = Split-Path -Parent $ancestor
    }
}
Assert-OutsideRepository $scratchDir

function Get-FreeBytes {
    return ([IO.DriveInfo]::new([IO.Path]::GetPathRoot($storageRoot))).AvailableFreeSpace
}

function Assert-FreeSpace {
    $free = Get-FreeBytes
    if ($free -lt ($MinimumFreeGB * 1GB)) {
        throw ('Build refused: E: has {0:N2} GiB free; at least {1} GiB required. Run workspace.ps1 clean or free space.' -f ($free / 1GB), $MinimumFreeGB)
    }
}

function Assert-NoBuild {
    $builders = @(Get-Process cargo, rustc, rustdoc -ErrorAction SilentlyContinue)
    if ($builders.Count -gt 0) {
        throw 'Cleanup refused while Cargo/Rust processes are running. Wait for the current build.'
    }
}

function ConvertTo-NativeArgument([AllowEmptyString()][string]$Value) {
    # Windows argv quoting: double backslashes only before quotes/end-quote.
    return '"' + [regex]::Replace([regex]::Replace($Value, '(\\*)"', '$1$1\"'), '(\\+)$', '$1$1') + '"'
}

function New-CargoJob {
    # Closing this private job also cleans up descendants that inherited a pipe
    # after Cargo itself exited. It never targets another Cargo invocation.
    if (-not ('CodeNess.StorageJob' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
namespace CodeNess {
    public sealed class StorageProcess : IDisposable {
        IntPtr handle;
        readonly int id;
        public StreamReader StandardOutput { get; private set; }
        public StreamReader StandardError { get; private set; }
        internal StorageProcess(IntPtr process, int processId) { handle = process; id = processId; }
        internal IntPtr Handle { get { return handle; } }
        internal void SetReaders(ref IntPtr stdout, ref IntPtr stderr) {
            StandardOutput = Reader(ref stdout);
            StandardError = Reader(ref stderr);
        }
        static StreamReader Reader(ref IntPtr pipe) {
            var owned = new SafeFileHandle(pipe, true);
            pipe = IntPtr.Zero;
            FileStream stream = null;
            try {
                stream = new FileStream(owned, FileAccess.Read, 4096, false);
                return new StreamReader(stream, new UTF8Encoding(false), false, 4096);
            } catch { if (stream != null) stream.Dispose(); else owned.Dispose(); throw; }
        }
        [DllImport("kernel32.dll", SetLastError=true)] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool GetExitCodeProcess(IntPtr process, out uint code);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool TerminateProcess(IntPtr process, uint code);
        [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
        public int Id { get { return id; } }
        public bool HasExited { get { return WaitForExit(0); } }
        public bool WaitForExit(int milliseconds) {
            uint result = WaitForSingleObject(handle, (uint)milliseconds);
            if (result == 0) return true;
            if (result == 258) return false;
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        public int ExitCode { get {
            uint code;
            if (!GetExitCodeProcess(handle, out code)) throw new Win32Exception();
            return unchecked((int)code);
        } }
        public void Terminate() {
            if (!TerminateProcess(handle, 1) && !HasExited) throw new Win32Exception();
        }
        public void Dispose() {
            if (StandardOutput != null) { StandardOutput.Dispose(); StandardOutput = null; }
            if (StandardError != null) { StandardError.Dispose(); StandardError = null; }
            if (handle != IntPtr.Zero) { CloseHandle(handle); handle = IntPtr.Zero; }
        }
    }
    public sealed class StorageJob : IDisposable {
        [StructLayout(LayoutKind.Sequential)] struct Basic {
            public long ProcessTime, JobTime;
            public uint Flags;
            public UIntPtr Minimum, Maximum;
            public uint Processes;
            public UIntPtr Affinity;
            public uint Priority, Scheduling;
        }
        [StructLayout(LayoutKind.Sequential)] struct Limits {
            public Basic Basic;
            public ulong ReadOps, WriteOps, OtherOps, ReadBytes, WriteBytes, OtherBytes;
            public UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory;
        }
        [StructLayout(LayoutKind.Sequential)] struct Security {
            public uint Length;
            public IntPtr Descriptor;
            [MarshalAs(UnmanagedType.Bool)] public bool Inherit;
        }
        [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] struct Startup {
            public uint Size;
            public string Reserved, Desktop, Title;
            public uint X, Y, XSize, YSize, XChars, YChars, Fill, Flags;
            public ushort Show, ReservedBytes;
            public IntPtr ReservedPointer, Input, Output, Error;
        }
        [StructLayout(LayoutKind.Sequential)] struct StartupEx {
            public Startup Startup;
            public IntPtr Attributes;
        }
        [StructLayout(LayoutKind.Sequential)] struct ProcessInformation {
            public IntPtr Process, Thread;
            public uint ProcessId, ThreadId;
        }
        [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
        static extern IntPtr CreateJobObject(IntPtr attributes, string name);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool SetInformationJobObject(IntPtr job, int infoClass, ref Limits info, uint length);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
        [DllImport("kernel32.dll", SetLastError=true)] static extern uint ResumeThread(IntPtr thread);
        [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
        static extern bool CreateProcess(string application, StringBuilder command, IntPtr processSecurity, IntPtr threadSecurity,
            bool inherit, uint flags, IntPtr environment, string cwd, ref StartupEx startup, out ProcessInformation process);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool CreatePipe(out IntPtr read, out IntPtr write, ref Security security, uint size);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool SetHandleInformation(IntPtr handle, uint mask, uint flags);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool DuplicateHandle(IntPtr sourceProcess, IntPtr source, IntPtr targetProcess, out IntPtr target, uint access, bool inherit, uint options);
        [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
        [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr GetStdHandle(int which);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool InitializeProcThreadAttributeList(IntPtr list, int count, uint flags, ref IntPtr size);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool UpdateProcThreadAttribute(IntPtr list, uint flags, IntPtr attribute, IntPtr value, IntPtr size, IntPtr previous, IntPtr returned);
        [DllImport("kernel32.dll")] static extern void DeleteProcThreadAttributeList(IntPtr list);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool TerminateProcess(IntPtr process, uint code);
        [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr process, uint milliseconds);
        [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
        IntPtr handle;
        public StorageJob() {
            handle = CreateJobObject(IntPtr.Zero, null);
            if (handle == IntPtr.Zero) throw new Win32Exception();
            var limits = new Limits(); limits.Basic.Flags = 0x2000;
            if (!SetInformationJobObject(handle, 9, ref limits, (uint)Marshal.SizeOf(typeof(Limits)))) {
                int error = Marshal.GetLastWin32Error(); Dispose(); throw new Win32Exception(error);
            }
        }
        static void Close(ref IntPtr value) {
            if (value != IntPtr.Zero && value != new IntPtr(-1)) CloseHandle(value);
            value = IntPtr.Zero;
        }
        static IntPtr InheritedStandardHandle(int which) {
            IntPtr source = GetStdHandle(which), duplicate;
            if (source == IntPtr.Zero || source == new IntPtr(-1)) return IntPtr.Zero;
            IntPtr current = GetCurrentProcess();
            if (!DuplicateHandle(current, source, current, out duplicate, 0, true, 2)) throw new Win32Exception();
            return duplicate;
        }
        public StorageProcess Start(ProcessStartInfo info) {
            IntPtr outputRead = IntPtr.Zero, outputWrite = IntPtr.Zero;
            IntPtr errorRead = IntPtr.Zero, errorWrite = IntPtr.Zero, input = IntPtr.Zero;
            IntPtr attributes = IntPtr.Zero, inheritedHandles = IntPtr.Zero;
            bool attributesInitialized = false;
            var native = new ProcessInformation();
            StorageProcess process = null;
            try {
                input = InheritedStandardHandle(-10);
                if (info.RedirectStandardOutput) {
                    var security = new Security { Length = (uint)Marshal.SizeOf(typeof(Security)), Inherit = true };
                    if (!CreatePipe(out outputRead, out outputWrite, ref security, 0)) throw new Win32Exception();
                    if (!SetHandleInformation(outputRead, 1, 0)) throw new Win32Exception();
                    if (!CreatePipe(out errorRead, out errorWrite, ref security, 0)) throw new Win32Exception();
                    if (!SetHandleInformation(errorRead, 1, 0)) throw new Win32Exception();
                } else {
                    outputWrite = InheritedStandardHandle(-11);
                    errorWrite = InheritedStandardHandle(-12);
                }
                // Whitelist only this child's std handles. The private job handle
                // is never inherited, so closing the wrapper really closes its job.
                var handles = new System.Collections.Generic.List<IntPtr>();
                foreach (IntPtr value in new [] { input, outputWrite, errorWrite }) {
                    if (value != IntPtr.Zero && !handles.Contains(value)) handles.Add(value);
                }
                IntPtr bytes = IntPtr.Zero;
                InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref bytes);
                if (bytes == IntPtr.Zero) throw new Win32Exception();
                attributes = Marshal.AllocHGlobal(bytes);
                if (!InitializeProcThreadAttributeList(attributes, 1, 0, ref bytes)) throw new Win32Exception();
                attributesInitialized = true;
                inheritedHandles = Marshal.AllocHGlobal(IntPtr.Size * handles.Count);
                for (int index = 0; index < handles.Count; index++) Marshal.WriteIntPtr(inheritedHandles, index * IntPtr.Size, handles[index]);
                if (!UpdateProcThreadAttribute(attributes, 0, new IntPtr(0x20002), inheritedHandles,
                    new IntPtr(IntPtr.Size * handles.Count), IntPtr.Zero, IntPtr.Zero)) throw new Win32Exception();
                var startup = new StartupEx();
                startup.Startup.Size = (uint)Marshal.SizeOf(typeof(StartupEx));
                startup.Startup.Flags = 0x100;
                startup.Startup.Input = input; startup.Startup.Output = outputWrite; startup.Startup.Error = errorWrite;
                startup.Attributes = attributes;
                uint flags = 0x4 | 0x80000; // CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT
                if (info.CreateNoWindow) flags |= 0x08000000;
                var command = new StringBuilder("\"" + info.FileName + "\" " + info.Arguments);
                if (!CreateProcess(info.FileName, command, IntPtr.Zero, IntPtr.Zero, true,
                    flags, IntPtr.Zero, info.WorkingDirectory, ref startup, out native)) throw new Win32Exception();
                // No child instruction may execute before job assignment succeeds.
                if (!AssignProcessToJobObject(handle, native.Process)) throw new Win32Exception();
                process = new StorageProcess(native.Process, unchecked((int)native.ProcessId));
                native.Process = IntPtr.Zero;
                if (info.RedirectStandardOutput) process.SetReaders(ref outputRead, ref errorRead);
                if (ResumeThread(native.Thread) != 1) throw new Win32Exception(Marshal.GetLastWin32Error());
                return process;
            } catch {
                // A failed assignment/resume never releases a runnable, unowned
                // process. Kill and reap using its owned handle, not a reused PID.
                if (process != null) {
                    try { process.Terminate(); process.WaitForExit(5000); } finally { process.Dispose(); }
                } else if (native.Process != IntPtr.Zero) {
                    TerminateProcess(native.Process, 1); WaitForSingleObject(native.Process, 5000);
                }
                throw;
            } finally {
                Close(ref native.Thread); Close(ref native.Process);
                Close(ref input); Close(ref outputWrite); Close(ref errorWrite);
                Close(ref outputRead); Close(ref errorRead);
                if (attributesInitialized) DeleteProcThreadAttributeList(attributes);
                if (attributes != IntPtr.Zero) Marshal.FreeHGlobal(attributes);
                if (inheritedHandles != IntPtr.Zero) Marshal.FreeHGlobal(inheritedHandles);
            }
        }
        public void Dispose() {
            if (handle != IntPtr.Zero) { CloseHandle(handle); handle = IntPtr.Zero; }
        }
    }
}

'@
    }
    return [CodeNess.StorageJob]::new()
}

function Invoke-GuardedCargo {
    $cargoCommand = (Get-Command cargo.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $cargoCommand
    $startInfo.Arguments = ($CargoArguments | ForEach-Object { ConvertTo-NativeArgument $_ }) -join ' '
    $startInfo.WorkingDirectory = $repoRoot
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = -not $Interactive
    $startInfo.RedirectStandardOutput = -not $Interactive
    $startInfo.RedirectStandardError = -not $Interactive
    if (-not $Interactive) {
        $startInfo.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
        $startInfo.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)
    }
    $job = New-CargoJob
    $process = $null
    try {
        try {
            $process = $job.Start($startInfo)
        }
        catch {
            throw "Could not start Cargo executable '$cargoCommand' in '$repoRoot': $($_.Exception.Message)"
        }
        $stdoutTask = $null
        $stderrTask = $null
        if (-not $Interactive) {
            $stdoutTask = $process.StandardOutput.ReadLineAsync()
            $stderrTask = $process.StandardError.ReadLineAsync()
        }
        $exitDrain = $null
        $lastSpaceCheck = [Diagnostics.Stopwatch]::StartNew()
        while (-not $process.HasExited -or $null -ne $stdoutTask -or $null -ne $stderrTask) {
            if ($process.HasExited -and $null -eq $exitDrain) {
                $exitDrain = [Diagnostics.Stopwatch]::StartNew()
            }
            if ($null -ne $exitDrain -and $exitDrain.ElapsedMilliseconds -gt 5000) {
                throw 'Cargo exited but its descendants kept redirected output open for more than 5 seconds.'
            }
            if ($null -ne $stdoutTask -and $stdoutTask.IsCompleted) {
                $line = $stdoutTask.GetAwaiter().GetResult()
                $stdoutTask = $null
                if ($null -ne $line) {
                    Write-Output $line
                    $stdoutTask = $process.StandardOutput.ReadLineAsync()
                }
            }
            if ($null -ne $stderrTask -and $stderrTask.IsCompleted) {
                $line = $stderrTask.GetAwaiter().GetResult()
                $stderrTask = $null
                if ($null -ne $line) {
                    [Console]::Error.WriteLine($line)
                    $stderrTask = $process.StandardError.ReadLineAsync()
                }
            }
            if (-not $script:skipCargoFreeSpaceGuard -and $lastSpaceCheck.ElapsedMilliseconds -ge 1000) {
                # Only our own Cargo process tree is stopped if its reserve runs out.
                Assert-FreeSpace
                $lastSpaceCheck.Restart()
            }
            if (-not ($null -ne $stdoutTask -and $stdoutTask.IsCompleted) -and
                -not ($null -ne $stderrTask -and $stderrTask.IsCompleted)) {
                Start-Sleep -Milliseconds 10
            }
        }
        $script:guardedCargoExitCode = $process.ExitCode
    }
    finally {
        $job.Dispose()
        if ($null -ne $process) {
            if (-not $process.HasExited) {
                if (-not $process.WaitForExit(5000)) {
                    $process.Terminate()
                    $process.WaitForExit(5000) | Out-Null
                }
            }
            $process.Dispose()
        }
    }
}

function Remove-StaleScratch {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param()
    Assert-NoBuild
    if (-not (Test-Path -LiteralPath $scratchDir)) { return }
    $cutoff = [DateTime]::UtcNow.AddDays(-$ScratchAgeDays)
    foreach ($item in Get-ChildItem -LiteralPath $scratchDir -Force) {
        $path = Assert-StoragePath $item.FullName
        if ($item.LastWriteTimeUtc -ge $cutoff) { continue }
        # A directory's mtime does not reflect writes to its descendants.
        # Check the entire tree, refusing links rather than following them.
        $pending = [Collections.Generic.Stack[string]]::new()
        $pending.Push($path)
        $stale = $true
        while ($pending.Count -gt 0) {
            $entryPath = Assert-StoragePath $pending.Pop()
            $entry = Get-Item -LiteralPath $entryPath -Force
            if ($entry.LastWriteTimeUtc -ge $cutoff) { $stale = $false }
            if ($entry.PSIsContainer) {
                foreach ($child in Get-ChildItem -LiteralPath $entryPath -Force) {
                    $pending.Push($child.FullName)
                }
            }
        }
        if ($stale -and $PSCmdlet.ShouldProcess($path, 'Remove expired CodeNess scratch')) {
            # Both the absolute target and every descendant have been checked.
            Remove-Item -LiteralPath $path -Recurse -Force
        }
    }
}

if ($PreserveScratch -and $Action -ne 'run') {
    throw '-PreserveScratch is supported only by the run action.'
}

if ($Action -eq 'status') {
    [pscustomobject]@{
        Target = $targetDir
        CargoHome = $cargoDir
        TemporaryFiles = $scratchDir
        FreeGiB = [math]::Round((Get-FreeBytes) / 1GB, 2)
        MinimumFreeGiB = $MinimumFreeGB
    }
    return
}

if ($Action -eq 'run' -and ($null -eq $CargoArguments -or $CargoArguments.Count -eq 0)) {
    throw 'Supply a Cargo command, for example: workspace.ps1 run check --locked --bin codeness'
}
if ($CleanCargoTarget -and $Action -ne 'clean') {
    throw '-CargoTarget is supported only by the clean action.'
}
if ($Action -eq 'run') {
    foreach ($argument in $CargoArguments) {
        if ($argument -eq '--') { break }
        if ($argument -match '^(--(target-dir|build-dir|config|root|out-dir)(=|$)|-Z|\+)' ) {
            throw "Cargo storage/toolchain overrides are not allowed in this wrapper: $argument"
        }
    }
}
if ($workspaceWhatIf -and $Action -eq 'run') {
    throw '-WhatIf is supported for cleanup only; no build was started.'
}
New-Item -ItemType Directory -Force -Path $controlDir -WhatIf:$false | Out-Null
$lockPath = Assert-StoragePath (Join-Path $controlDir 'codeness.lock')
try {
    $lease = [IO.File]::Open($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
}
catch {
    throw 'Another CodeNess workspace build or cleanup holds the storage lock. Wait for it to finish.'
}
$savedEnvironment = @{}
$exitCode = 0
try {
    if ($Action -eq 'clean') {
        Remove-StaleScratch -WhatIf:$workspaceWhatIf
        if ($CleanCargoTarget) {
            if ($workspaceWhatIf) {
                Write-Output "WhatIf: cargo clean --manifest-path $(Join-Path $repoRoot 'Cargo.toml') (target directory $targetDir)"
                return
            }
            $scoped = @{
                CARGO_HOME = $cargoDir
                CARGO_INSTALL_ROOT = $cargoDir
                CARGO_TARGET_DIR = $targetDir
                CARGO_BUILD_TARGET_DIR = $targetDir
                CARGO_BUILD_BUILD_DIR = $targetDir
                # Keep clean-process temp outside target because Cargo removes
                # the target tree while this process is still running.
                CARGO_TARGET_TMPDIR = $controlDir
                TEMP = $controlDir
                TMP = $controlDir
                TMPDIR = $controlDir
                npm_config_cache = (Assert-StoragePath (Join-Path $storageRoot 'npm-cache'))
                CARGO_BUILD_JOBS = '2'
                RUSTUP_AUTO_INSTALL = '0'
            }
            foreach ($name in $scoped.Keys) {
                $savedEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
                [Environment]::SetEnvironmentVariable($name, $scoped[$name], 'Process')
            }
            New-Item -ItemType Directory -Force -Path $controlDir, $cargoDir | Out-Null
            # Cleanup must still work after the free-space guard stops builds.
            # Cargo's target is pinned above and the wrapper lock excludes builds.
            $CargoArguments = @('clean')
            $script:skipCargoFreeSpaceGuard = $true
            try { Invoke-GuardedCargo }
            finally { $script:skipCargoFreeSpaceGuard = $false }
            if ($script:guardedCargoExitCode -ne 0) {
                throw "cargo clean failed with exit code $script:guardedCargoExitCode"
            }
        }
        return
    }
    Assert-FreeSpace
    $stamp = Assert-StoragePath (Join-Path $controlDir 'last-cleanup')
    if (-not $PreserveScratch -and (-not (Test-Path -LiteralPath $stamp) -or (Get-Item -LiteralPath $stamp).LastWriteTimeUtc -lt [DateTime]::UtcNow.AddDays(-1))) {
        # Evidence-preserving validation must not delete old artifacts or defer
        # the next normal cleanup. Keep the lease and free-space guard active.
        # Do not interrupt a build launched outside this wrapper.
        if (@(Get-Process cargo, rustc, rustdoc -ErrorAction SilentlyContinue).Count -eq 0) {
            Remove-StaleScratch
            [IO.File]::WriteAllText($stamp, [DateTime]::UtcNow.ToString('O'))
        }
    }
    $scoped = @{
        CARGO_HOME = $cargoDir
        CARGO_INSTALL_ROOT = $cargoDir
        CARGO_TARGET_DIR = $targetDir
        CARGO_BUILD_TARGET_DIR = $targetDir
        CARGO_BUILD_BUILD_DIR = $targetDir
        CARGO_TARGET_TMPDIR = $scratchDir
        TEMP = $scratchDir
        TMP = $scratchDir
        TMPDIR = $scratchDir
        npm_config_cache = (Assert-StoragePath (Join-Path $storageRoot 'npm-cache'))
        CARGO_BUILD_JOBS = '2'
        RUSTUP_AUTO_INSTALL = '0'
    }
    foreach ($name in $scoped.Keys) {
        $savedEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $scoped[$name], 'Process')
    }
    New-Item -ItemType Directory -Force -Path $scratchDir, $cargoDir | Out-Null
    Invoke-GuardedCargo
    $exitCode = $script:guardedCargoExitCode
    Assert-FreeSpace
}
finally {
    foreach ($name in $savedEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $savedEnvironment[$name], 'Process')
    }
    $lease.Dispose()
}
exit $exitCode
