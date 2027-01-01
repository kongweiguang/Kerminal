# Three-theme private desktop acceptance for the plugin host type form; real http-check Sidecar plugin, production panel and result Tab.
# @author kongweiguang
param(
    [Parameter(Mandatory)][string]$ExecutablePath,
    [Parameter(Mandatory)][string]$PluginPath,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [ValidateSet('light','dark','system','all')][string]$Theme='all',
    [ValidateRange(60,600)][int]$TimeoutSeconds=180
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'

function Assert-PluginHostFormTrue {
    # Every gate carries theme and evidence path, so failures can be traced directly to a specific process artifact.
    # @author kongweiguang
    param([bool]$Condition,[string]$Message)
    if(-not $Condition){throw $Message}
}

function Assert-PluginHostFormPng {
    # Only check the real PNG header and IHDR dimensions; empty frames or truncated files cannot pose as offline screenshots.
    # @author kongweiguang
    param([string]$Path,[string]$Phase)
    if(-not (Test-Path -LiteralPath $Path -PathType Leaf)){throw "Missing GPUI offscreen frame: $Phase"}
    $bytes=[IO.File]::ReadAllBytes($Path)
    if($bytes.Length -lt 24 -or $bytes[0] -ne 137 -or $bytes[1] -ne 80 -or $bytes[2] -ne 78 -or $bytes[3] -ne 71){throw "Invalid PNG: $Phase"}
    $width=([int]$bytes[16] -shl 24) -bor ([int]$bytes[17] -shl 16) -bor ([int]$bytes[18] -shl 8) -bor [int]$bytes[19]
    $height=([int]$bytes[20] -shl 24) -bor ([int]$bytes[21] -shl 16) -bor ([int]$bytes[22] -shl 8) -bor [int]$bytes[23]
    if($width -lt 100 -or $height -lt 100){throw "Empty GPUI offscreen frame: $Phase"}
}
function Initialize-RestartLauncher {
    # Normal restart and bounded CLI packaging share an exclusive Job; only parameters and the successor handle change, without copying production restart logic.
    # @author kongweiguang
    $tokens=$null; $errors=$null
    $ast=[Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'native-desktop-launcher.ps1'),[ref]$tokens,[ref]$errors)
    if($errors.Count){throw 'Cannot parse the existing native launcher.'}
    $parts=[Collections.Generic.List[string]]::new()
    foreach($name in @('Get-NativeDesktopLauncherSource','Replace-NativeDesktopLauncherPart','Stop-OwnedDesktopProbe')){
        $matches=@($ast.FindAll({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -ceq $name},$true))
        if($matches.Count -ne 1){throw "Launcher function missing or ambiguous: $name"}
        $parts.Add($matches[0].Extent.Text)
    }
    $jobs=@($ast.FindAll({param($n) $n -is [Management.Automation.Language.AssignmentStatementAst] -and $n.Left.Extent.Text -ceq '$jobSource'},$true))
    $launch=@($ast.FindAll({param($n) $n -is [Management.Automation.Language.IfStatementAst] -and $n.Extent.Text.StartsWith("if (-not ('Kerminal.NativeDesktopAcceptance.NativeDesktopLauncher'",[StringComparison]::Ordinal)},$true))
    if($jobs.Count -ne 1 -or $launch.Count -ne 1){throw 'Complete Job launcher not found.'}
    $parts.Add($jobs[0].Extent.Text); $parts.Add($launch[0].Extent.Text)
    $source=($parts -join "`n").Replace('$PSScriptRoot',("'"+$PSScriptRoot.Replace("'","''")+"'"))
    $command='+ " --native-acceptance --output-dir " + QuoteArgument(outputDirectory) + " --theme " + QuoteArgument(Environment.GetEnvironmentVariable("KERMINAL_ACCEPTANCE_THEME") ?? "system")'
    if($source.Split($command).Count -ne 2){throw 'Native launcher command changed.'}
    $packageCommand='+ (packageInput == null ? "" : " package --dir " + QuoteArgument(packageInput) + " --out " + QuoteArgument(packageOutput))'
    $source=$source.Replace($command,$packageCommand).Replace('Kerminal.NativeDesktopAcceptance','Kerminal.PluginRestartAcceptance')
    $compile='Add-Type -TypeDefinition ($source + "`n" + $jobSource) -Language CSharp'
    $private=@'
    $source = Replace-NativeDesktopLauncherPart $source 'public static NativeDesktopProcess Start(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, uint width, uint height)' '/* 普通重启沿用原始入口，不能意外带上打包参数。 */ public static NativeDesktopProcess Start(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, uint width, uint height) { return StartCore(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, width, height, null, null); } /* 打包进程也必须在创建时加入专属 Job，参数只按 Windows 命令行规则引用。 */ public static NativeDesktopProcess StartPackage(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, string packageInput, string packageOutput) { if (String.IsNullOrWhiteSpace(packageInput) || String.IsNullOrWhiteSpace(packageOutput)) throw new ArgumentException("Package paths are required."); return StartCore(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, 0, 0, packageInput, packageOutput); } /* 所有入口复用同一安全启动及句柄所有权。 */ private static NativeDesktopProcess StartCore(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, uint width, uint height, string packageInput, string packageOutput)'
    $source = Replace-NativeDesktopLauncherPart $source 'public JobSnapshot GetJobSnapshot() { return ProbeJob.Query(_jobHandle); }' 'public JobSnapshot GetJobSnapshot() { return ProbeJob.Query(_jobHandle); } public bool ContainsProcess(IntPtr process) { return RestartHandle.IsInJob(process, _jobHandle); }'
'@
    if($source.Split($compile).Count -ne 2){throw 'Native launcher compile point changed.'}
    $source=$source.Replace($compile,($private+"`n"+$compile))
    $restartHandleSource=@'
namespace Kerminal.PluginRestartAcceptance {
    using System;
    using System.ComponentModel;
    using System.Runtime.InteropServices;
    using System.Text;
    public sealed class RestartHandle : IDisposable {
        private IntPtr handle;
        public int ProcessId { get; private set; }
        public string Executable { get; private set; }
        [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool IsProcessInJob(IntPtr process, IntPtr job, out bool member);
        [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool QueryFullProcessImageNameW(IntPtr process, uint flags, StringBuilder name, ref uint size);
        [DllImport("kernel32.dll", SetLastError=true)] static extern uint WaitForSingleObject(IntPtr process, uint milliseconds);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool GetExitCodeProcess(IntPtr process, out uint code);
        [DllImport("kernel32.dll", SetLastError=true)] static extern bool CloseHandle(IntPtr handle);
        [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
        [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);
        // Hold only real processes that entered this run's Job and are not yet allowed to exit; the handle is later used for waiting and exit code reads.
        public static RestartHandle Open(int pid, NativeDesktopProcess owner) {
            IntPtr process=OpenProcess(0x00101000,false,checked((uint)pid));
            if(process==IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(),"Opening successor process failed");
            try {
                if(!owner.ContainsProcess(process)) throw new InvalidOperationException("Successor escaped the owned Job");
                uint size=32768; var path=new StringBuilder((int)size);
                if(!QueryFullProcessImageNameW(process,0,path,ref size)) throw new Win32Exception(Marshal.GetLastWin32Error());
                var result=new RestartHandle{handle=process,ProcessId=pid,Executable=path.ToString()}; process=IntPtr.Zero; return result;
            } finally {if(process!=IntPtr.Zero && !CloseHandle(process)) throw new Win32Exception(Marshal.GetLastWin32Error());}
        }
        // Job membership is based on kernel handles, not on guessing inheritance from parent PID or process name.
        public static bool IsInJob(IntPtr process,IntPtr job) {
            bool member; if(!IsProcessInJob(process,job,out member)) throw new Win32Exception(Marshal.GetLastWin32Error()); return member;
        }
        // The default desktop side samples the user's foreground PID; the private desktop must not replace the user's foreground window.
        public static uint ForegroundProcessId() {uint pid; GetWindowThreadProcessId(GetForegroundWindow(),out pid); return pid;}
        // Keep the same kernel object identity until acceptance ends; PID reuse of an exited process does not change the result.
        public bool WaitForExit(uint milliseconds) {
            if(handle==IntPtr.Zero) throw new ObjectDisposedException("RestartHandle");
            uint result=WaitForSingleObject(handle,milliseconds); if(result==0) return true; if(result==258) return false; throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        // Only a signaled handle allows reading the exit code; STILL_ACTIVE never counts as a natural exit.
        public uint GetExitCode() {if(!WaitForExit(0)) throw new InvalidOperationException("Process is still running"); uint code; if(!GetExitCodeProcess(handle,out code)) throw new Win32Exception(Marshal.GetLastWin32Error()); return code;}
        // Exit and Job cleanup are confirmed by the caller first; release failures are reported upward directly.
        public void Dispose() {if(handle!=IntPtr.Zero){if(!CloseHandle(handle)) throw new Win32Exception(Marshal.GetLastWin32Error()); handle=IntPtr.Zero;}}
    }
}
'@
    $source=$source.Replace($compile,'Add-Type -TypeDefinition ($source + "`n" + $jobSource + "`n" + $restartHandleSource) -Language CSharp')
    . ([scriptblock]::Create($source))
}

function Close-OwnedRestartProcess {
    # Attempt stopping and releasing independently, then aggregate all failures; Dispose must not erase wait or Job cleanup errors.
    # @author kongweiguang
    param($Process,[string]$Name)
    $failures=[Collections.Generic.List[object]]::new()
    if($null -ne $Process){
        try {
            if($Process.GetJobSnapshot().ActiveProcesses -gt 0){$Process.TerminateJob(1)}
            if(-not $Process.WaitForExit(10000)){throw "Owned process did not terminate: $Name"}
            $settle=[Diagnostics.Stopwatch]::StartNew()
            while($Process.GetJobSnapshot().ActiveProcesses -gt 0 -and $settle.ElapsedMilliseconds -lt 10000){Start-Sleep -Milliseconds 100}
            if($Process.GetJobSnapshot().ActiveProcesses -gt 0){throw "Owned Job still has descendants: $Name"}
        } catch {$failures.Add($_.Exception)}
        try {$Process.Dispose()} catch {$failures.Add($_.Exception)}
    }
    if($failures.Count -eq 1){throw $failures[0]}
    if($failures.Count -gt 1){throw [System.AggregateException]::new([System.Exception[]]$failures.ToArray())}
}

$repository=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$executable=[IO.Path]::GetFullPath($ExecutablePath)
$plugin=[IO.Path]::GetFullPath($PluginPath)
$base=[IO.Path]::GetFullPath($OutputDirectory)
if(Test-Path -LiteralPath $base){throw 'Host form acceptance output must not exist.'}
[void][IO.Directory]::CreateDirectory($base)
Initialize-RestartLauncher
$candidate=(Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant()
$previous=@{}
$names=@('KERMINAL_PLUGIN_HOST_FORM_OUTPUT','KERMINAL_PLUGIN_HOST_FORM_PLUGIN','KERMINAL_PLUGIN_HOST_FORM_THEME')
foreach($name in $names){$previous[$name]=[Environment]::GetEnvironmentVariable($name,'Process')}
$process=$null
$failure=$null
$receipts=@()
try {
    [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_HOST_FORM_PLUGIN',$plugin,'Process')
    foreach($currentTheme in $(if($Theme -ceq 'all'){@('light','dark','system')}else{@($Theme)})) {
        $output=Join-Path $base $currentTheme
        # The output root is created atomically by the candidate; pre-creating the directory in the script would fail the must-be-new-directory isolation gate.
        [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_HOST_FORM_OUTPUT',$output,'Process')
        [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_HOST_FORM_THEME',$currentTheme,'Process')
        $desktop='KerminalRail-settings-plugin-host-form-'+[guid]::NewGuid().ToString('N')
        $process=[Kerminal.PluginRestartAcceptance.NativeDesktopLauncher]::Start($executable,$repository,$output,(Join-Path $base "$currentTheme.stdout.log"),(Join-Path $base "$currentTheme.stderr.log"),$desktop,1200,800)
        if(-not $process.WaitForExit([uint32]($TimeoutSeconds*1000))){throw "Host form acceptance timed out: $currentTheme"}
        if($process.GetExitCode() -ne 0){throw "Host form acceptance failed: $currentTheme; stderr=$(Join-Path $base "$currentTheme.stderr.log")"}
        $report=Get-Content -LiteralPath (Join-Path $output 'report.json') -Raw | ConvertFrom-Json
        Assert-PluginHostFormTrue ($report.candidateSha256 -ceq $candidate) "Candidate hash mismatch: $currentTheme"
        Assert-PluginHostFormTrue ($report.shutdownComplete -eq $true) "Shutdown incomplete: $currentTheme"
        Assert-PluginHostFormTrue ($report.theme -ceq $currentTheme) "Theme mismatch: $currentTheme"
        Assert-PluginHostFormTrue ($report.hostType -ceq 'kerminal.http-check/http-endpoint') "Host type mismatch: $currentTheme"
        Assert-PluginHostFormTrue (-not [string]::IsNullOrWhiteSpace([string]$report.hostId)) "Host id missing: $currentTheme"
        Assert-PluginHostFormTrue (-not [string]::IsNullOrWhiteSpace([string]$report.testStatus)) "host.test status missing: $currentTheme"
        Assert-PluginHostFormTrue ($report.savedHost.configuration.url -ceq 'https://example.com/') "Saved host configuration missing url: $currentTheme"
        Assert-PluginHostFormTrue ($report.resultTab.contentId -ceq 'kerminal.http-check/http-result') "Result tab mismatch: $currentTheme"
        Assert-PluginHostFormTrue ($report.nativeIsolation.isolationProven -eq $true) "Isolation not proven: $currentTheme"
        Assert-PluginHostFormPng (Join-Path $output 'host-form.png') "$currentTheme form"
        Assert-PluginHostFormPng (Join-Path $output 'host-result.png') "$currentTheme result"
        $settle=[Diagnostics.Stopwatch]::StartNew()
        while($process.GetJobSnapshot().ActiveProcesses -gt 0 -and $settle.ElapsedMilliseconds -lt 15000){Start-Sleep -Milliseconds 100}
        Assert-PluginHostFormTrue ($process.GetJobSnapshot().ActiveProcesses -eq 0) "Live descendants: $currentTheme"
        $processId=$process.ProcessId
        # The desktop handle is closed in Dispose; the same object's final state is still read afterwards, without misreporting early.
        $process.Dispose()
        Assert-PluginHostFormTrue ($process.DesktopClosed -eq $true) "Private desktop handle not closed: $currentTheme"
        $process=$null
        $receipts+=[pscustomobject]@{Theme=$currentTheme;ProcessId=$processId;Report="$currentTheme/report.json";DesktopName=$desktop;DesktopHandleClosed=$true;HostId=$report.hostId;TestStatus=$report.testStatus;ResultTab=$report.resultTab.contentId}
    }
    if((Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant() -cne $candidate){throw 'Candidate changed during acceptance.'}
    [pscustomobject]@{SchemaVersion=1;CandidateSha256=$candidate;PluginDirectory=$plugin;Mode='private-desktop-production-host-form';Runs=$receipts;NetworkProbeScope='example.com is unreachable in this environment; plugin explicit failure text is the observed host.test outcome';InputMode='production panel form controls; no synthetic pointer input'}|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $base 'acceptance-report.json') -Encoding utf8NoBOM
} catch {
    $failure=$_
} finally {
    foreach($name in $names){try{[Environment]::SetEnvironmentVariable($name,$previous[$name],'Process')}catch{}}
    if($null -ne $process){try{if($process.GetJobSnapshot().ActiveProcesses -gt 0){$process.TerminateJob(1)}}catch{};try{$process.Dispose()}catch{}}
}
if($null -ne $failure){throw $failure}
