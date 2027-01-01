# @author kongweiguang
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-NativeDesktopLauncherSource {
    # Read the existing private desktop launcher by syntax tree and verify each replacement point is unique, avoiding launching the normal user desktop on a mismatch.
    # The current settings-parity launcher already has Job, suspended creation and handle cleanup built in; here only the command anchors,
    # isolated directories and namespace differences required by general desktop acceptance are kept, preserving private desktop creation without injecting a second Job layer.
    # @author kongweiguang
    $tokens = $null
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'settings-parity.ps1'), [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw '无法解析私有桌面启动器' }
    $matches = @($ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and $node.Left.Extent.Text -ceq '$script:NativeDesktopLauncherSource' }, $true))
    if ($matches.Count -ne 1 -or $matches[0].Right.Expression -isnot [System.Management.Automation.Language.StringConstantExpressionAst]) { throw '私有桌面启动器不唯一' }
    # Normalize newlines before matching the whole method body, so CRLF vs LF differences do not split a structural anchor in two.
    $source = $matches[0].Right.Expression.Value.Replace("`r`n", "`n")
    $defaultCommand = '+ " --native-acceptance --output-dir " + QuoteArgument(outputDirectory) + " --theme " + QuoteArgument(Environment.GetEnvironmentVariable("KERMINAL_ACCEPTANCE_THEME") ?? "system")'
    $replacements = @{
        'string scope = Environment.GetEnvironmentVariable("KERMINAL_SETTINGS_ACCEPTANCE_SCOPE");' = 'string scope = "suggestions";'
        'var profileRoot = System.IO.Path.Combine(outputDirectory, "config");' = 'var profileRoot = outputDirectory + "-profile"; System.IO.Directory.CreateDirectory(System.IO.Path.Combine(profileRoot, "AppData", "Local")); System.IO.Directory.CreateDirectory(System.IO.Path.Combine(profileRoot, "AppData", "Roaming"));'
        'variables["USERPROFILE"] = profileRoot;' = 'var systemRoot = System.IO.Directory.GetParent(Environment.SystemDirectory)?.FullName; if (String.IsNullOrWhiteSpace(systemRoot) || !System.IO.Path.IsPathFullyQualified(systemRoot)) throw new InvalidOperationException("无法确定 Windows 系统目录"); var systemDrive = System.IO.Path.GetPathRoot(systemRoot)?.TrimEnd(System.IO.Path.DirectorySeparatorChar); if (String.IsNullOrWhiteSpace(systemDrive)) throw new InvalidOperationException("无法确定 Windows 系统盘"); var programData = System.IO.Path.Combine(profileRoot, "ProgramData"); var temp = System.IO.Path.Combine(profileRoot, "Temp"); System.IO.Directory.CreateDirectory(programData); System.IO.Directory.CreateDirectory(temp); variables["SystemRoot"] = systemRoot; variables["windir"] = systemRoot; variables["SystemDrive"] = systemDrive; variables["ProgramData"] = programData; variables["ALLUSERSPROFILE"] = programData; variables["TEMP"] = temp; variables["TMP"] = temp; variables["USERPROFILE"] = profileRoot;'
        'namespace Kerminal.SettingsParity' = 'namespace Kerminal.NativeDesktopAcceptance'
    }
    foreach ($entry in $replacements.GetEnumerator()) {
        $first = $source.IndexOf($entry.Key, [StringComparison]::Ordinal)
        if ($first -lt 0 -or $source.IndexOf($entry.Key, $first + $entry.Key.Length, [StringComparison]::Ordinal) -ge 0) { throw "启动器替换点发生变化：$($entry.Key)" }
        $source = $source.Replace($entry.Key, $entry.Value)
    }
    # The current launcher puts the command in the nine-parameter entry and the implementation in StartCore; derived consumers still use the eight-parameter entry as the
    # injection anchor for command and Job. First turn the nine-parameter entry into a delegate, then move the command to the eight-parameter entry and rename the
    # implementation, avoiding plugin-restart's existing transform renaming the eight-parameter body to StartCore and making it recurse into itself.
    $nineParameterBody = @'
        {
            string command = QuoteArgument(executable)
                + " --settings-acceptance --output-dir " + QuoteArgument(outputDirectory)
                + " --width " + width.ToString(CultureInfo.InvariantCulture)
                + " --height " + height.ToString(CultureInfo.InvariantCulture);
            return StartCore(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, useJobObject, command, false);
        }
'@
    $nineParameterDelegation = @'
        {
            return Start(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, width, height);
        }
'@
    $source = Replace-NativeDesktopLauncherPart $source $nineParameterBody.Replace("`r`n", "`n") $nineParameterDelegation.Replace("`r`n", "`n")
    $eightParameterBody = @'
        {
            return Start(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, width, height, false);
        }
'@
    $eightParameterCommand = @"
        {
            string command = QuoteArgument(executable)
                $defaultCommand;
            return StartCoreImpl(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, true, command, false);
        }
"@
    $source = Replace-NativeDesktopLauncherPart $source $eightParameterBody.Replace("`r`n", "`n") $eightParameterCommand.Replace("`r`n", "`n")
    $source = Replace-NativeDesktopLauncherPart $source 'private static NativeDesktopProcess StartCore(' 'private static NativeDesktopProcess StartCoreImpl('
    $source = Replace-NativeDesktopLauncherPart $source 'return StartCore(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, useJobObject, command.ToString(), true);' 'return StartCoreImpl(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, useJobObject, command.ToString(), true);'
    return $source
}

function Replace-NativeDesktopLauncherPart {
    # The settings launcher comes from another script; inject job constraints only when the structure matches exactly.
    # @author kongweiguang
    param([string]$Source, [string]$Old, [string]$New)
    $first = $Source.IndexOf($Old, [StringComparison]::Ordinal)
    if ($first -lt 0 -or $Source.IndexOf($Old, $first + $Old.Length, [StringComparison]::Ordinal) -ge 0) { throw "私有桌面启动器作业注入点发生变化：$Old" }
    return $Source.Replace($Old, $New)
}

function Stop-OwnedDesktopProbe {
    # The Job is bound before the candidate's first thread resumes and only terminates processes inherited by this run; avoids PID reuse and killing by name.
    # @author kongweiguang
    param([Parameter(Mandatory)]$Process)
    $snapshot = $Process.GetJobSnapshot()
    if ($snapshot.ActiveProcesses -gt 0) { $Process.TerminateJob(1) }
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while ($Process.GetJobSnapshot().ActiveProcesses -gt 0 -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 100 }
    if ($Process.GetJobSnapshot().ActiveProcesses -gt 0) { throw '验收 Job 仍有活动进程' }
    if (-not $Process.WaitForExit(10000)) { $Process.Terminate(1) }
    if (-not $Process.WaitForExit(10000)) { throw '探针进程未退出' }
}

$jobSource = @'
namespace Kerminal.NativeDesktopAcceptance {
    public sealed class JobSnapshot {
        public uint TotalProcesses, ActiveProcesses, TerminatedProcesses;
    }
    internal static class ProbeJob {
        [System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
        private struct Accounting {
            public long UserTime, KernelTime, PeriodUserTime, PeriodKernelTime;
            public uint PageFaults, TotalProcesses, ActiveProcesses, TerminatedProcesses;
        }
        [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet=System.Runtime.InteropServices.CharSet.Unicode, SetLastError=true)]
        private static extern System.IntPtr CreateJobObjectW(System.IntPtr attributes, string name);
        // Windows pointer alignment must match JOBOBJECT_EXTENDED_LIMIT_INFORMATION, avoiding setting only surface flags.
        [System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
        private struct BasicLimits {
            public long PerProcessUserTimeLimit, PerJobUserTimeLimit;
            public uint LimitFlags;
            public System.UIntPtr MinimumWorkingSetSize, MaximumWorkingSetSize;
            public uint ActiveProcessLimit;
            public System.UIntPtr Affinity;
            public uint PriorityClass, SchedulingClass;
        }
        [System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
        private struct IoCounters {
            public ulong ReadOperationCount, WriteOperationCount, OtherOperationCount;
            public ulong ReadTransferCount, WriteTransferCount, OtherTransferCount;
        }
        [System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
        private struct ExtendedLimits {
            public BasicLimits BasicLimitInformation;
            public IoCounters IoInfo;
            public System.UIntPtr ProcessMemoryLimit, JobMemoryLimit, PeakProcessMemoryUsed, PeakJobMemoryUsed;
        }
        [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool SetInformationJobObject(System.IntPtr job, int informationClass, ref ExtendedLimits information, uint length);
        [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool QueryInformationJobObject(System.IntPtr job, int informationClass, out Accounting information, uint length, out uint written);
        [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool TerminateJobObject(System.IntPtr job, uint code);
        [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
        internal static extern uint ResumeThread(System.IntPtr thread);
        [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool CloseHandle(System.IntPtr handle);

        // The Job is not inheritable; set kill-on-close before creating the child process, and on configuration failure close the handle and refuse to start.
        internal static System.IntPtr Create() {
            var job=CreateJobObjectW(System.IntPtr.Zero,null);
            if(job==System.IntPtr.Zero) throw new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error(),"创建验收 Job 失败");
            try {
                var limits=new ExtendedLimits();
                limits.BasicLimitInformation.LimitFlags=0x00002000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                if(!SetInformationJobObject(job,9,ref limits,(uint)System.Runtime.InteropServices.Marshal.SizeOf(typeof(ExtendedLimits))))
                    throw new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error(),"配置验收 Job 关闭即终止失败");
                return job;
            } catch(System.Exception setupError) {
                if(!CloseHandle(job))
                    throw new System.AggregateException("验收 Job 配置失败且句柄未关闭",setupError,new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error()));
                throw;
            }
        }
        // Using the Job kernel count instead of reopening a PID can check descendants left by an exited parent.
        internal static JobSnapshot Query(System.IntPtr job) {
            if(job==System.IntPtr.Zero) throw new System.ObjectDisposedException("acceptance job");
            Accounting stats; uint written;
            if(!QueryInformationJobObject(job,1,out stats,(uint)System.Runtime.InteropServices.Marshal.SizeOf(typeof(Accounting)),out written))
                throw new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error(),"读取验收 Job 状态失败");
            return new JobSnapshot { TotalProcesses=stats.TotalProcesses, ActiveProcesses=stats.ActiveProcesses, TerminatedProcesses=stats.TerminatedProcesses };
        }
        // Only applies to this exclusive Job; the active count must still be read back before closing.
        internal static void Terminate(System.IntPtr job,uint code) {
            if(!TerminateJobObject(job,code)) throw new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error(),"终止验收 Job 失败");
        }
        // Both steps must be attempted independently and keep their own errors; a close failure must not mask the earlier startup exception.
        internal static void Abort(System.IntPtr job,System.Collections.Generic.List<System.Exception> errors) {
            try {
                if(!TerminateJobObject(job,1)) errors.Add(new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error(),"终止启动失败的验收 Job 失败"));
            } catch(System.Exception error) { errors.Add(new System.InvalidOperationException("终止启动失败的验收 Job 出错",error)); }
            try {
                if(!CloseHandle(job)) errors.Add(new System.ComponentModel.Win32Exception(System.Runtime.InteropServices.Marshal.GetLastWin32Error(),"关闭启动失败的验收 Job 失败"));
            } catch(System.Exception error) { errors.Add(new System.InvalidOperationException("关闭启动失败的验收 Job 出错",error)); }
        }
    }
}
'@

if (-not ('Kerminal.NativeDesktopAcceptance.NativeDesktopLauncher' -as [type])) {
    $source = Get-NativeDesktopLauncherSource
    # The current launcher already has Job built in; here only the query and terminate methods shared by consumers are added, without copying creation and cleanup logic.
    $jobMethods = @'
        // The Job handle belongs only to the launcher; the returned count is unaffected by PID reuse.
        public JobSnapshot GetJobSnapshot() { return ProbeJob.Query(_jobHandle); }
        // Terminate only the process set bound together with the candidate's first thread.
        public void TerminateJob(uint code) { ProbeJob.Terminate(_jobHandle, code); }
'@
    $source = Replace-NativeDesktopLauncherPart $source '        public void Dispose()' ($jobMethods + "`n" + '        public void Dispose()')
    Add-Type -TypeDefinition ($source + "`n" + $jobSource) -Language CSharp
}
