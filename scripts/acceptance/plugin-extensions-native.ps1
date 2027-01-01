# @author kongweiguang
param(
    [Parameter(Mandatory)][string]$ExecutablePath,
    [Parameter(Mandatory)][string]$LocalPackagePath,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [ValidateSet('light','dark','system','all')][string]$Theme='all',
    [string]$PythonPath='python',
    [ValidateRange(60,900)][int]$TimeoutSeconds=300
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'

function Get-ExtensionsStrictBoolean {
    # A normal ConvertFrom-Json boolean can only be bool; strings and numbers must not pass through implicit conversion.
    # @author kongweiguang
    param($Value,[string]$Field)
    if($Value -isnot [bool]){throw "Invalid boolean field: $Field"}
    return [bool]$Value
}

function Assert-ExtensionsBoolean {
    # Expected values are matched just as strictly, preventing non-empty strings like "false" from counting as true.
    # @author kongweiguang
    param($Value,[string]$Field,[bool]$Expected)
    $actual=Get-ExtensionsStrictBoolean -Value $Value -Field $Field
    if($actual -ne $Expected){throw "Unexpected boolean field: $Field"}
}

function Get-ExtensionsStrictInteger {
    # Accept only Int32/Int64 produced by ConvertFrom-Json; reject numeric strings, floats, NaN, missing and out-of-range values.
    # @author kongweiguang
    param($Value,[string]$Field,[long]$Minimum=0,[long]$Maximum=[long]::MaxValue)
    if($Value -isnot [int] -and $Value -isnot [long]){throw "Invalid integer field: $Field"}
    $number=[long]$Value
    if($number -lt $Minimum -or $number -gt $Maximum){throw "Out of range integer field: $Field"}
    return $number
}

function Get-ExtensionsStrictNumber {
    # Viewport and scale factor are JSON floats; accept only real numeric types, rejecting strings and booleans.
    # @author kongweiguang
    param($Value,[string]$Field)
    if($Value -is [bool] -or ($Value -isnot [int] -and $Value -isnot [long] -and $Value -isnot [double] -and $Value -isnot [single] -and $Value -isnot [decimal])){
        throw "Invalid number field: $Field"
    }
    $number=[double]$Value
    if([double]::IsNaN($number) -or [double]::IsInfinity($number)){throw "Invalid number field: $Field"}
    return $number
}

function Get-ExtensionsStrictString {
    # Identity, theme and close scope must be actual non-empty strings; null or arrays must not take part in comparisons.
    # @author kongweiguang
    param($Value,[string]$Field)
    if($Value -isnot [string] -or [string]::IsNullOrWhiteSpace($Value)){throw "Invalid string field: $Field"}
    return $Value
}

function Assert-ExtensionsString {
    # Key enums must match literally, preventing case or whitespace aliases from counting as the same evidence.
    # @author kongweiguang
    param($Value,[string]$Field,[string]$Expected)
    $actual=Get-ExtensionsStrictString -Value $Value -Field $Field
    if($actual -cne $Expected){throw "Unexpected string field: $Field"}
    return $actual
}

function Assert-ExtensionsDigest {
    # Digests are normalized to lowercase hex, preventing case differences or short strings from counting as candidate identity.
    # @author kongweiguang
    param($Value,[string]$Field)
    $actual=Get-ExtensionsStrictString -Value $Value -Field $Field
    if($actual -cnotmatch '^[0-9a-f]{64}$'){throw "Invalid digest field: $Field"}
    return $actual
}

function Get-ExtensionsStringSet {
    # JSON arrays must be unique string sets; duplicates would let equal counts hide identity substitution.
    # @author kongweiguang
    param($Value,[string]$Field)
    if($Value -isnot [System.Collections.IList]){throw "Invalid string array field: $Field"}
    $items=[Collections.Generic.List[string]]::new()
    foreach($item in $Value){
        if($item -isnot [string] -or [string]::IsNullOrWhiteSpace($item)){throw "Invalid string array field: $Field"}
        if($items.Contains($item)){throw "Duplicate string array entry: $Field"}
        $items.Add($item)
    }
    return $items.ToArray()
}

function Get-ExtensionsSnapshotPage {
    # Page state is embedded in the snapshot's page field; missing fields or wrong types must fail explicitly instead of being silently skipped.
    # @author kongweiguang
    param($Snapshot,[string]$Field)
    if($null -eq $Snapshot -or $Snapshot -isnot [pscustomobject]){throw "Missing snapshot: $Field"}
    $property=$Snapshot.PSObject.Properties['page']
    if($null -eq $property -or $property.Value -isnot [pscustomobject]){throw "Missing page snapshot: $Field"}
    return $property.Value
}

function Get-ExtensionsProperty {
    # Missing fields and null must be distinguished; under StrictMode, directly accessing a missing property cannot locate the error at the caller's field name.
    # Wrap the return value with a unary comma: PowerShell function output enumerates arrays, so returning an empty array becomes $null,
    # making legitimate empty collections like batch_items fail strict type checks; the comma wrapper preserves single-item array, scalar and null semantics.
    # @author kongweiguang
    param($Object,[string]$Name,[string]$Field)
    if($null -eq $Object -or $Object -isnot [pscustomobject]){throw "Invalid object field: $Field"}
    $property=$Object.PSObject.Properties[$Name]
    if($null -eq $property){throw "Missing field: $Field"}
    return ,$property.Value
}

function Get-ExtensionsGroups {
    # Group order, counts and collapse facts of the unified list must come from the real snapshot; duplicate, unknown or out-of-order groups must not pass.
    # @author kongweiguang
    param($Page,[string]$Field)
    $value=Get-ExtensionsProperty -Object $Page -Name 'groups' -Field "$Field.groups"
    if($value -isnot [System.Collections.IList]){throw "Invalid group array field: $Field.groups"}
    $rank=[Collections.Generic.Dictionary[string,int]]::new([StringComparer]::Ordinal)
    $rank.Add('installed',0); $rank.Add('builtin',1); $rank.Add('pending',2); $rank.Add('market',3)
    $seen=[Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $last=-1
    $groups=[Collections.Generic.List[object]]::new()
    foreach($group in $value){
        if($null -eq $group -or $group -isnot [pscustomobject]){throw "Invalid group entry: $Field.groups"}
        $kind=Get-ExtensionsStrictString -Value (Get-ExtensionsProperty -Object $group -Name 'kind' -Field "$Field.groups.kind") -Field "$Field.groups.kind"
        if(-not $rank.ContainsKey($kind)){throw "Unknown group kind: $Field.groups.kind"}
        if(-not $seen.Add($kind)){throw "Duplicate group kind: $Field.groups.kind"}
        $count=Get-ExtensionsStrictInteger -Value (Get-ExtensionsProperty -Object $group -Name 'count' -Field "$Field.groups.count") -Field "$Field.groups.count" -Minimum 1
        $collapsed=Get-ExtensionsStrictBoolean -Value (Get-ExtensionsProperty -Object $group -Name 'collapsed' -Field "$Field.groups.collapsed") -Field "$Field.groups.collapsed"
        $current=$rank[$kind]
        if($current -le $last){throw "Group order is not canonical: $Field.groups.kind"}
        $last=$current
        $groups.Add([pscustomobject]@{Kind=$kind;Count=$count;Collapsed=$collapsed})
    }
    if($groups.Count -eq 0){throw "Empty group array: $Field.groups"}
    return $groups.ToArray()
}

function Get-ExtensionsGroup {
    # Look up a group by stable kind; missing returns null, and the caller decides whether that group is required.
    # @author kongweiguang
    param($Groups,[string]$Kind)
    foreach($group in $Groups){
        if($group.Kind -ceq $Kind){return $group}
    }
    return $null
}

function Assert-ExtensionsUnifiedPage {
    # The unified list snapshot must prove group deduplication, built-in collapse facts and batch scope at once; return state or pending counts cannot substitute.
    # @author kongweiguang
    param($Snapshot,[string]$Field,[bool]$BuiltinCollapsed,[bool]$BackToList=$true)
    $page=Get-ExtensionsSnapshotPage -Snapshot $Snapshot -Field $Field
    [void](Get-ExtensionsStrictInteger -Value (Get-ExtensionsProperty -Object $page -Name 'catalog_entries' -Field "$Field.catalog_entries") -Field "$Field.catalog_entries" -Minimum 2 -Maximum 2)
    [void](Get-ExtensionsStrictInteger -Value (Get-ExtensionsProperty -Object $page -Name 'pending' -Field "$Field.pending") -Field "$Field.pending" -Minimum 2 -Maximum 2)
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'offline' -Field "$Field.offline") -Field "$Field.offline" -Expected $false
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'busy' -Field "$Field.busy") -Field "$Field.busy" -Expected $false
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'confirmation_visible' -Field "$Field.confirmation_visible") -Field "$Field.confirmation_visible" -Expected $false
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'pending_restart' -Field "$Field.pending_restart") -Field "$Field.pending_restart" -Expected $true
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'back_to_list' -Field "$Field.back_to_list") -Field "$Field.back_to_list" -Expected $BackToList
    foreach($name in @('error','catalog_error','state_error','readme_error')){
        if($null -ne (Get-ExtensionsProperty -Object $page -Name $name -Field "$Field.$name")){throw "Unified list reported $name`: $Field"}
    }
    [void](Get-ExtensionsStrictInteger -Value (Get-ExtensionsProperty -Object $page -Name 'update_candidates' -Field "$Field.update_candidates") -Field "$Field.update_candidates" -Minimum 0 -Maximum 0)
    $batchItems=@(Get-ExtensionsStringSet -Value (Get-ExtensionsProperty -Object $page -Name 'batch_items' -Field "$Field.batch_items") -Field "$Field.batch_items")
    if($batchItems.Count -ne 0){throw "Unexpected batch items in unified list: $Field.batch_items"}
    if($null -ne (Get-ExtensionsProperty -Object $page -Name 'batch_progress' -Field "$Field.batch_progress")){throw "Unexpected batch progress in unified list: $Field.batch_progress"}
    $groups=@(Get-ExtensionsGroups -Page $page -Field $Field)
    if($groups.Count -ne 3){throw "Unified list must contain exactly builtin, pending and market groups: $Field.groups"}
    if($null -ne (Get-ExtensionsGroup -Groups $groups -Kind 'installed')){throw "Current fixture has no installed records; installed group must be absent: $Field.groups"}
    $builtin=Get-ExtensionsGroup -Groups $groups -Kind 'builtin'
    if($null -eq $builtin){throw "Builtin group is missing: $Field.groups"}
    if($builtin.Collapsed -ne $BuiltinCollapsed){throw "Builtin group collapsed fact does not match the phase: $Field"}
    $pending=Get-ExtensionsGroup -Groups $groups -Kind 'pending'
    if($null -eq $pending -or $pending.Count -ne 2){throw "Pending group must contain the two submitted installs: $Field.groups"}
    $market=Get-ExtensionsGroup -Groups $groups -Kind 'market'
    if($null -eq $market -or $market.Count -ne 1){throw "Market group must contain only the remaining catalog entry: $Field.groups"}
    $installed=Get-ExtensionsStrictInteger -Value (Get-ExtensionsProperty -Object $page -Name 'installed' -Field "$Field.installed") -Field "$Field.installed" -Minimum 1
    if($installed -ne $builtin.Count){throw "Installed count must equal the builtin group when no external records exist: $Field.installed"}
    return $page
}

function Assert-ExtensionsSourcePage {
    # The three snapshots of the source scenario must prove the popup actually toggles, saves without error and keeps the fixture address as source;
    # missing fields must not default to false/null, otherwise missing UI evidence would falsely pass.
    # @author kongweiguang
    param($Snapshot,[string]$Field,[string]$Url,[bool]$DialogOpen,[bool]$Saving)
    $page=Get-ExtensionsSnapshotPage -Snapshot $Snapshot -Field $Field
    [void](Assert-ExtensionsString -Value (Get-ExtensionsProperty -Object $page -Name 'source_url' -Field "$Field.source_url") -Field "$Field.source_url" -Expected $Url)
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'source_dialog_open' -Field "$Field.source_dialog_open") -Field "$Field.source_dialog_open" -Expected $DialogOpen
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $page -Name 'source_saving' -Field "$Field.source_saving") -Field "$Field.source_saving" -Expected $Saving
    if($null -ne (Get-ExtensionsProperty -Object $page -Name 'source_error' -Field "$Field.source_error")){throw "Source dialog reported an error: $Field.source_error"}
    return $page
}

function Get-ExtensionsJobActiveProcesses {
    # Job counts come from the controlled C# launcher's uint; reject null, strings or floats in shutdown decisions.
    # @author kongweiguang
    param([Parameter(Mandatory)]$Process,[string]$Stage)
    $snapshot=$Process.GetJobSnapshot()
    if($null -eq $snapshot){throw "Missing Job snapshot: $Stage"}
    if($snapshot.ActiveProcesses -isnot [uint32]){throw "Invalid Job active process count: $Stage"}
    return [uint32]$snapshot.ActiveProcesses
}

function Get-ExtensionsFrameDimensions {
    # Logical viewport comes from the real window size at each stage; screenshot pixel size must be the actual draw target of that viewport times the scale factor.
    # The narrow-window stage must not reuse the wide-window 1200x800, otherwise wrongly sized screenshots would count as passing.
    # @author kongweiguang
    param($Viewport,$Scale,[string]$Stage,[double]$ExpectedWidth=1200.0,[double]$ExpectedHeight=800.0)
    if($Viewport -isnot [System.Collections.IList] -or $Viewport.Count -ne 2){throw "Invalid viewport: $Stage"}
    $width=Get-ExtensionsStrictNumber -Value $Viewport[0] -Field 'viewport.width'
    $height=Get-ExtensionsStrictNumber -Value $Viewport[1] -Field 'viewport.height'
    if([Math]::Abs($width-$ExpectedWidth) -gt 0.5 -or [Math]::Abs($height-$ExpectedHeight) -gt 0.5){throw "Unexpected logical viewport: $Stage"}
    $scale=Get-ExtensionsStrictNumber -Value $Scale -Field 'scaleFactor'
    if($scale -le 0){throw "Invalid scale factor: $Stage"}
    return [pscustomobject]@{
        Width=[int][Math]::Round($width*$scale,[MidpointRounding]::AwayFromZero)
        Height=[int][Math]::Round($height*$scale,[MidpointRounding]::AwayFromZero)
        ViewportWidth=$width
        ViewportHeight=$height
        Scale=$scale
    }
}

function Assert-ExtensionsFrameDimensions {
    # PNG structure checks only prove the file and draw size; without same-frame feature pixels they must not extend to theme or system composition evidence.
    # @author kongweiguang
    param($Evidence,$Expected,[string]$Phase)
    # InspectPng returns the C# PngEvidence; pscustomobject type checks must not misjudge a real receipt as missing.
    if($null -eq $Evidence -or $null -eq $Evidence.PSObject.Properties['Width'] -or $null -eq $Evidence.PSObject.Properties['Height'] -or $null -eq $Evidence.PSObject.Properties['IdatBytes'] -or $null -eq $Evidence.PSObject.Properties['Chunks'] -or $null -eq $Evidence.PSObject.Properties['Sha256']){throw "Missing PNG evidence: $Phase"}
    if($Evidence.Width -isnot [int] -or $Evidence.Height -isnot [int] -or ($Evidence.IdatBytes -isnot [int] -and $Evidence.IdatBytes -isnot [long]) -or $Evidence.Chunks -isnot [int]){throw "Invalid PNG evidence types: $Phase"}
    if($Evidence.Width -ne $Expected.Width -or $Evidence.Height -ne $Expected.Height){throw "Screenshot dimensions do not match the reported viewport: $Phase"}
    if([long]$Evidence.IdatBytes -le 0 -or [int]$Evidence.Chunks -lt 3){throw "Screenshot has no complete image stream: $Phase"}
    if($Evidence.Sha256 -isnot [string] -or $Evidence.Sha256 -cnotmatch '^[0-9a-f]{64}$'){throw "Invalid screenshot digest: $Phase"}
}

function Initialize-ExtensionsNativeEvidence {
    # PNG parsing and input desktop reading both happen in this process, without trusting candidate self-reports; desktop handles are read-only and always closed.
    # @author kongweiguang
    if('Kerminal.PluginExtensionsAcceptance.NativeEvidence' -as [type]){return}
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

namespace Kerminal.PluginExtensionsAcceptance {
    public sealed class PngEvidence {
        public int Width, Height, BitDepth, ColorType;
        public long IdatBytes;
        public int Chunks;
        public string Sha256;
    }
    public static class NativeEvidence {
        [DllImport("user32.dll", SetLastError=true)]
        static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
        [DllImport("user32.dll", SetLastError=true)]
        static extern bool CloseDesktop(IntPtr desktop);
        [DllImport("user32.dll", EntryPoint="GetUserObjectInformationW", CharSet=CharSet.Unicode, SetLastError=true)]
        static extern bool GetUserObjectInformation(IntPtr handle, int index, StringBuilder value, uint length, out uint needed);

        // The input desktop only reads the name and closes the handle immediately; it does not switch desktops or send input.
        public static string InputDesktop() {
            IntPtr desktop=OpenInputDesktop(0,false,0x0001);
            if(desktop==IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(),"OpenInputDesktop failed");
            try { return Name(desktop); }
            finally { if(!CloseDesktop(desktop)) throw new Win32Exception(Marshal.GetLastWin32Error(),"CloseDesktop failed"); }
        }
        static string Name(IntPtr handle) {
            StringBuilder buffer=new StringBuilder(4096);
            uint needed;
            if(!GetUserObjectInformation(handle,2,buffer,8192,out needed)) throw new Win32Exception(Marshal.GetLastWin32Error(),"GetUserObjectInformationW failed");
            string result=buffer.ToString();
            if(String.IsNullOrWhiteSpace(result) || needed>8192) throw new InvalidOperationException("Invalid input desktop name");
            return result;
        }

        static readonly uint[] CrcTable=BuildCrcTable();
        static uint[] BuildCrcTable() {
            uint[] table=new uint[256];
            for(uint n=0;n<256;n++){
                uint c=n;
                for(int k=0;k<8;k++) c=((c&1)!=0)?(0xEDB88320u^(c>>1)):(c>>1);
                table[n]=c;
            }
            return table;
        }
        static uint Crc(byte[] bytes,int offset,int length) {
            uint crc=0xFFFFFFFFu;
            for(int i=offset;i<offset+length;i++) crc=unchecked(CrcTable[(int)((crc^bytes[i])&0xFF)]^(crc>>8));
            return crc^0xFFFFFFFFu;
        }
        static uint BigUInt32(byte[] bytes,int offset) {
            return ((uint)bytes[offset]<<24)|((uint)bytes[offset+1]<<16)|((uint)bytes[offset+2]<<8)|bytes[offset+3];
        }
        // Verify signature, CRC, IHDR dimensions, IDAT and IEND chunk by chunk, rejecting forged headers or truncated images.
        public static PngEvidence InspectPng(byte[] bytes) {
            if(bytes==null || bytes.Length<57) throw new InvalidDataException("PNG is too short.");
            byte[] signature=new byte[]{137,80,78,71,13,10,26,10};
            for(int i=0;i<signature.Length;i++) if(bytes[i]!=signature[i]) throw new InvalidDataException("PNG signature is invalid.");
            PngEvidence evidence=new PngEvidence();
            int offset=8; bool first=true; bool ended=false; bool idat=false;
            while(offset<bytes.Length){
                if(offset+12>bytes.Length) throw new InvalidDataException("PNG chunk header is incomplete.");
                uint length=BigUInt32(bytes,offset);
                if(length>0x7FFFFFFFu) throw new InvalidDataException("PNG chunk length is invalid.");
                long next=(long)offset+12L+(long)length;
                if(next>bytes.Length) throw new InvalidDataException("PNG chunk length is invalid.");
                string type=Encoding.ASCII.GetString(bytes,offset+4,4);
                uint expected=Crc(bytes,offset+4,4+(int)length);
                uint actual=BigUInt32(bytes,offset+8+(int)length);
                if(expected!=actual) throw new InvalidDataException("PNG chunk CRC is invalid: "+type);
                evidence.Chunks++;
                if(first){
                    if(type!="IHDR" || length!=13) throw new InvalidDataException("PNG must start with a 13-byte IHDR.");
                    evidence.Width=(int)BigUInt32(bytes,offset+8);
                    evidence.Height=(int)BigUInt32(bytes,offset+12);
                    evidence.BitDepth=bytes[offset+16];
                    evidence.ColorType=bytes[offset+17];
                    if(evidence.Width<=0 || evidence.Height<=0 || evidence.Width>16384 || evidence.Height>16384) throw new InvalidDataException("PNG dimensions are invalid.");
                    first=false;
                } else if(type=="IHDR") {
                    throw new InvalidDataException("PNG has a duplicate IHDR.");
                }
                if(type=="IDAT"){ idat=true; evidence.IdatBytes+=(long)length; }
                else if(type=="IEND"){
                    if(length!=0) throw new InvalidDataException("PNG IEND is not empty.");
                    ended=true; offset=(int)next; break;
                }
                offset=(int)next;
            }
            if(first) throw new InvalidDataException("PNG IHDR is missing.");
            if(!idat || evidence.IdatBytes<=0) throw new InvalidDataException("PNG has no image data.");
            if(!ended) throw new InvalidDataException("PNG IEND is missing.");
            if(offset!=bytes.Length) throw new InvalidDataException("PNG has trailing bytes after IEND.");
            using(SHA256 sha=SHA256.Create()) {
                evidence.Sha256=BitConverter.ToString(sha.ComputeHash(bytes)).Replace("-","").ToLowerInvariant();
            }
            return evidence;
        }
    }
}
'@ -Language CSharp
}

function Read-ExtensionsPngEvidence {
    # Read only regular files in this run's output directory; every screenshot must go through full PNG chunk parsing.
    # @author kongweiguang
    param([Parameter(Mandatory)][string]$Path)
    if(-not (Test-Path -LiteralPath $Path -PathType Leaf)){throw "Missing native screenshot: $Path"}
    $bytes=[IO.File]::ReadAllBytes($Path)
    return [Kerminal.PluginExtensionsAcceptance.NativeEvidence]::InspectPng($bytes)
}

function Assert-ExtensionsAcceptanceReport {
    # The launcher accepts only native JSON types and re-verifies UI receipts, isolation, install set, close scope and frame evidence boundaries item by item.
    # @author kongweiguang
    param($Report,[int]$ProcessId,[string]$Candidate,[string]$PackageHash,[string]$Theme,[string]$Desktop,[string]$InputDesktop)
    if($null -eq $Report -or $Report -isnot [pscustomobject]){throw 'Acceptance report is missing.'}
    [void](Get-ExtensionsStrictInteger -Value $Report.schemaVersion -Field 'report.schemaVersion' -Minimum 1 -Maximum 1)
    [void](Assert-ExtensionsString -Value $Report.mode -Field 'report.mode' -Expected 'private-desktop-composition')
    [void](Assert-ExtensionsString -Value $Report.theme -Field 'report.theme' -Expected $Theme)
    [void](Assert-ExtensionsString -Value $Report.desktopName -Field 'report.desktopName' -Expected $Desktop)
    [void](Assert-ExtensionsString -Value $Report.shutdownScope -Field 'report.shutdownScope' -Expected 'composition-resources-only')
    [void](Assert-ExtensionsString -Value $Report.isolationScope -Field 'report.isolationScope' -Expected 'candidate-win32-thread-snapshot')
    Assert-ExtensionsBoolean -Value $Report.quitReceipt -Field 'report.quitReceipt' -Expected $true
    Assert-ExtensionsBoolean -Value $Report.resourcesShutdownComplete -Field 'report.resourcesShutdownComplete' -Expected $true
    Assert-ExtensionsBoolean -Value $Report.runtimeShutdownObserved -Field 'report.runtimeShutdownObserved' -Expected $false
    # Keyboard evidence must match the current candidate: list focus is established by one pointer click, followed by real Home/End/arrow keys.
    [void](Assert-ExtensionsString -Value $Report.inputMode -Field 'report.inputMode' -Expected 'synthetic GPUI pointer dispatch to focus the extension list plus real Home/End/arrow keystrokes; production file-picker result entry')

    $reportProcess=Get-ExtensionsStrictInteger -Value $Report.processId -Field 'report.processId' -Minimum 1 -Maximum ([long][uint32]::MaxValue)
    if($reportProcess -ne $ProcessId){throw 'Acceptance report belongs to another process.'}
    if((Assert-ExtensionsDigest -Value $Report.candidateSha256 -Field 'report.candidateSha256') -cne $Candidate){throw 'Acceptance report belongs to another candidate.'}
    if((Assert-ExtensionsDigest -Value $Report.localPackageSha256 -Field 'report.localPackageSha256') -cne $PackageHash){throw 'Acceptance report used another local package.'}

    $isolation=$Report.nativeIsolation
    if($null -eq $isolation -or $isolation -isnot [pscustomobject]){throw 'Native isolation evidence is missing.'}
    Assert-ExtensionsBoolean -Value $isolation.platformSupported -Field 'isolation.platformSupported' -Expected $true
    Assert-ExtensionsBoolean -Value $isolation.isolationProven -Field 'isolation.isolationProven' -Expected $true
    $isolationProcess=Get-ExtensionsStrictInteger -Value $isolation.processId -Field 'isolation.processId' -Minimum 1 -Maximum ([long][uint32]::MaxValue)
    [void](Get-ExtensionsStrictInteger -Value $isolation.uiThreadId -Field 'isolation.uiThreadId' -Minimum 1 -Maximum ([long][uint32]::MaxValue))
    $isolationDesktop=Assert-ExtensionsString -Value $isolation.uiThreadDesktopName -Field 'isolation.uiThreadDesktopName' -Expected $Desktop
    $isolationInput=Get-ExtensionsStrictString -Value $isolation.inputDesktopName -Field 'isolation.inputDesktopName'
    if($isolationProcess -ne $ProcessId){throw 'Native isolation snapshot belongs to another process.'}
    if($isolationInput -cne $InputDesktop){throw 'Native isolation input desktop does not match the launcher sample.'}
    if($isolationDesktop.Equals($isolationInput,[StringComparison]::OrdinalIgnoreCase)){throw 'Candidate UI thread is on the input desktop.'}
    $foregroundProperty=$isolation.PSObject.Properties['foregroundWindowPid']
    if($null -ne $foregroundProperty -and $null -ne $foregroundProperty.Value){
        $foreground=Get-ExtensionsStrictInteger -Value $foregroundProperty.Value -Field 'isolation.foregroundWindowPid' -Minimum 1 -Maximum ([long][uint32]::MaxValue)
        if($foreground -eq $ProcessId){throw 'Candidate occupied the input desktop foreground.'}
    }

    $dimensions=Get-ExtensionsFrameDimensions -Viewport $Report.viewport -Scale $Report.scaleFactor -Stage 'report'
    $frame=$Report.frameEvidence
    if($null -eq $frame -or $frame -isnot [pscustomobject]){throw 'Frame evidence is missing.'}
    [void](Assert-ExtensionsString -Value $frame.source -Field 'frame.source' -Expected 'gpui-render-to-image')
    [void](Assert-ExtensionsString -Value $frame.validation -Field 'frame.validation' -Expected 'png-structure-crc-and-dimensions')
    Assert-ExtensionsBoolean -Value $frame.featurePixelsChecked -Field 'frame.featurePixelsChecked' -Expected $false
    [void](Assert-ExtensionsString -Value $frame.systemComposition -Field 'frame.systemComposition' -Expected 'not-observed')

    $market=Get-ExtensionsSnapshotPage -Snapshot $Report.market -Field 'market'
    [void](Get-ExtensionsStrictInteger -Value $market.catalog_entries -Field 'market.catalog_entries' -Minimum 2 -Maximum 2)
    Assert-ExtensionsBoolean -Value $market.busy -Field 'market.busy' -Expected $false
    Assert-ExtensionsBoolean -Value $market.offline -Field 'market.offline' -Expected $false
    if($null -ne $market.error){throw 'Market page reported an error.'}

    # Source save evidence must come from a real header click and settings readback: config, runtime source and launcher-injected address
    # are identical, and all three snapshots (before popup, open, after save) keep the correct source and error state.
    $source=$Report.source
    if($null -eq $source -or $source -isnot [pscustomobject]){throw 'Source save evidence is missing.'}
    [void](Assert-ExtensionsString -Value $source.entry -Field 'source.entry' -Expected 'real header button opens the window dialog; unchanged backfilled fixture URL is saved through the settings CAS and load_settings read-back')
    [void](Assert-ExtensionsString -Value $source.screenshot -Field 'source.screenshot' -Expected 'source-dialog.png')
    $configUrl=Get-ExtensionsStrictString -Value $source.configUrl -Field 'source.configUrl'
    $runtimeUrl=Get-ExtensionsStrictString -Value $source.runtimeUrl -Field 'source.runtimeUrl'
    $expectedUrl=Get-ExtensionsStrictString -Value $source.expectedUrl -Field 'source.expectedUrl'
    foreach($url in @($configUrl,$runtimeUrl,$expectedUrl)){
        if($url -cnotmatch '^http://127\.0\.0\.1:\d{1,5}/catalog\.json$'){throw 'Source URL is not the loopback fixture catalog: source'}
    }
    if($configUrl -cne $runtimeUrl -or $runtimeUrl -cne $expectedUrl){throw 'Source config, runtime and expected URLs disagree: source'}
    Assert-ExtensionsBoolean -Value $source.configMatchesRuntime -Field 'source.configMatchesRuntime' -Expected $true
    [void](Assert-ExtensionsSourcePage -Snapshot $source.before -Field 'source.before' -Url $expectedUrl -DialogOpen $false -Saving $false)
    [void](Assert-ExtensionsSourcePage -Snapshot $source.dialog -Field 'source.dialog' -Url $expectedUrl -DialogOpen $true -Saving $false)
    $sourceSaved=Assert-ExtensionsSourcePage -Snapshot $source.saved -Field 'source.saved' -Url $expectedUrl -DialogOpen $false -Saving $false
    [void](Get-ExtensionsStrictInteger -Value (Get-ExtensionsProperty -Object $sourceSaved -Name 'catalog_entries' -Field 'source.saved.catalog_entries') -Field 'source.saved.catalog_entries' -Minimum 2 -Maximum 2)
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $sourceSaved -Name 'offline' -Field 'source.saved.offline') -Field 'source.saved.offline' -Expected $false
    Assert-ExtensionsBoolean -Value (Get-ExtensionsProperty -Object $sourceSaved -Name 'busy' -Field 'source.saved.busy') -Field 'source.saved.busy' -Expected $false

    $selection=Get-ExtensionsSnapshotPage -Snapshot $Report.selection -Field 'selection'
    [void](Assert-ExtensionsString -Value $selection.selected -Field 'selection.selected' -Expected 'acme.market-two')

    $catalogConfirmation=Get-ExtensionsSnapshotPage -Snapshot $Report.catalogConfirmation -Field 'catalogConfirmation'
    [void](Assert-ExtensionsString -Value $catalogConfirmation.confirmation_kind -Field 'catalogConfirmation.confirmation_kind' -Expected 'install')
    [void](Assert-ExtensionsString -Value $catalogConfirmation.confirmation_id -Field 'catalogConfirmation.confirmation_id' -Expected 'acme.market-two')

    $catalogInstalled=Get-ExtensionsSnapshotPage -Snapshot $Report.catalogInstalled -Field 'catalogInstalled'
    [void](Get-ExtensionsStrictInteger -Value $catalogInstalled.pending -Field 'catalogInstalled.pending' -Minimum 1 -Maximum 1)
    Assert-ExtensionsBoolean -Value $catalogInstalled.busy -Field 'catalogInstalled.busy' -Expected $false
    Assert-ExtensionsBoolean -Value $catalogInstalled.confirmation_visible -Field 'catalogInstalled.confirmation_visible' -Expected $false
    Assert-ExtensionsBoolean -Value $catalogInstalled.pending_restart -Field 'catalogInstalled.pending_restart' -Expected $true

    $confirmation=Get-ExtensionsSnapshotPage -Snapshot $Report.confirmation -Field 'confirmation'
    Assert-ExtensionsBoolean -Value $confirmation.confirmation_visible -Field 'confirmation.confirmation_visible' -Expected $true
    Assert-ExtensionsBoolean -Value $confirmation.busy -Field 'confirmation.busy' -Expected $false
    [void](Assert-ExtensionsString -Value $confirmation.confirmation_kind -Field 'confirmation.confirmation_kind' -Expected 'file')
    [void](Assert-ExtensionsString -Value $confirmation.confirmation_id -Field 'confirmation.confirmation_id' -Expected 'acme.file-search')
    $permissions=Get-ExtensionsStringSet -Value $confirmation.confirmation_permissions -Field 'confirmation.confirmation_permissions'
    if($permissions -notcontains 'full-access'){throw 'Real package confirmation did not declare full-access.'}

    $installed=Get-ExtensionsSnapshotPage -Snapshot $Report.installed -Field 'installed'
    [void](Get-ExtensionsStrictInteger -Value $installed.pending -Field 'installed.pending' -Minimum 2 -Maximum 2)
    Assert-ExtensionsBoolean -Value $installed.busy -Field 'installed.busy' -Expected $false
    Assert-ExtensionsBoolean -Value $installed.confirmation_visible -Field 'installed.confirmation_visible' -Expected $false
    Assert-ExtensionsBoolean -Value $installed.pending_restart -Field 'installed.pending_restart' -Expected $true
    if($null -ne $installed.error){throw 'Extensions page reported an error after installation.'}

    # Unified list evidence must come from real group snapshots: built-in groups start collapsed, expand to false, and collapse back to true;
    # the current fixture has no installed external records, so the installed group is missing, candidate count is 0, and batch update is not natively covered.
    if($null -ne $Report.PSObject.Properties['installedTab']){throw 'The report still contains installedTab evidence.'}
    $unified=$Report.unifiedList
    if($null -eq $unified -or $unified -isnot [pscustomobject]){throw 'Unified list evidence is missing.'}
    [void](Assert-ExtensionsString -Value $unified.entry -Field 'unifiedList.entry' -Expected 'real unified list; builtin group header click toggles expansion')
    $unifiedShots=Get-ExtensionsStringSet -Value $unified.screenshots -Field 'unifiedList.screenshots'
    $expectedUnifiedShots=@('unified-list.png','builtin-expanded.png','builtin-collapsed.png')
    if($unifiedShots.Count -ne $expectedUnifiedShots.Count){throw 'Invalid unified screenshots: unifiedList.screenshots'}
    foreach($shot in $expectedUnifiedShots){if($unifiedShots -cnotcontains $shot){throw 'Invalid unified screenshots: unifiedList.screenshots'}}
    Assert-ExtensionsBoolean -Value $unified.installedGroupObserved -Field 'unifiedList.installedGroupObserved' -Expected $false
    [void](Get-ExtensionsStrictInteger -Value $unified.updateCandidates -Field 'unifiedList.updateCandidates' -Minimum 0 -Maximum 0)
    Assert-ExtensionsBoolean -Value $unified.batchUpdateNativeCovered -Field 'unifiedList.batchUpdateNativeCovered' -Expected $false
    [void](Get-ExtensionsStrictString -Value $unified.batchUpdateNotCoveredReason -Field 'unifiedList.batchUpdateNotCoveredReason')
    [void](Assert-ExtensionsUnifiedPage -Snapshot $unified.collapsed -Field 'unifiedList.collapsed' -BuiltinCollapsed $true)
    [void](Assert-ExtensionsUnifiedPage -Snapshot $unified.expanded -Field 'unifiedList.expanded' -BuiltinCollapsed $false)
    [void](Assert-ExtensionsUnifiedPage -Snapshot $unified.collapsedAgain -Field 'unifiedList.collapsedAgain' -BuiltinCollapsed $true)

    $narrow=$Report.narrow
    if($null -eq $narrow -or $narrow -isnot [pscustomobject]){throw 'Narrow evidence is missing.'}
    [void](Get-ExtensionsFrameDimensions -Viewport $narrow.viewport -Scale $Report.scaleFactor -Stage 'narrow' -ExpectedWidth 700.0 -ExpectedHeight 800.0)
    $narrowShots=Get-ExtensionsStringSet -Value $narrow.screenshots -Field 'narrow.screenshots'
    $expectedNarrowShots=@('narrow-list.png','narrow-detail.png','narrow-list-returned.png')
    if($narrowShots.Count -ne $expectedNarrowShots.Count){throw 'Invalid narrow screenshots: narrow.screenshots'}
    foreach($shot in $expectedNarrowShots){if($narrowShots -cnotcontains $shot){throw 'Invalid narrow screenshots: narrow.screenshots'}}
    $narrowList=Assert-ExtensionsUnifiedPage -Snapshot $narrow.list -Field 'narrow.list' -BuiltinCollapsed $true
    $narrowDetail=Assert-ExtensionsUnifiedPage -Snapshot $narrow.detail -Field 'narrow.detail' -BuiltinCollapsed $true -BackToList $false
    [void](Assert-ExtensionsString -Value $narrowDetail.selected -Field 'narrow.detail.selected' -Expected 'acme.market-one')
    $narrowReturned=Assert-ExtensionsUnifiedPage -Snapshot $narrow.returned -Field 'narrow.returned' -BuiltinCollapsed $true
    foreach($page in @($narrowList,$narrowDetail,$narrowReturned)){
        $width=Get-ExtensionsStrictNumber -Value $page.content_width -Field 'narrow.content_width'
        if($width -ge 700.0){throw 'Narrow evidence did not report a single-column content width: narrow.content_width'}
    }
    if($narrow.dpi200PercentTested -isnot [bool] -or $narrow.dpi200PercentTested){throw 'Narrow DPI claim is invalid: narrow.dpi200PercentTested'}

    $pendingIds=Get-ExtensionsStringSet -Value $Report.pendingPluginIds -Field 'report.pendingPluginIds'
    # Authoritative state is sorted lexicographically; set comparison only looks at unique identity, independent of install order.
    $pendingSorted=@($pendingIds | Sort-Object -CaseSensitive)
    $expectedSorted=@(@('acme.file-search','acme.market-two') | Sort-Object -CaseSensitive)
    if($pendingIds.Count -ne 2 -or ($pendingSorted -join "`n") -cne ($expectedSorted -join "`n")){throw 'Authoritative pending plugin set is not exactly the two expected installs.'}
    $pendingCount=Get-ExtensionsStrictInteger -Value $Report.pendingCountReadBack -Field 'report.pendingCountReadBack' -Minimum 2 -Maximum 2
    if($pendingCount -ne $pendingIds.Count){throw 'Pending count does not match the authoritative plugin identities.'}
    return $dimensions
}

function Stop-ExtensionsOwnedProcess {
    # On Job query failure still try to terminate this run's Job, keeping query, terminate, wait, desktop and handle release errors separately.
    # @author kongweiguang
    param([Parameter(Mandatory)]$Process)
    $errors=[Collections.Generic.List[Exception]]::new()
    $active=$null
    try {$active=Get-ExtensionsJobActiveProcesses -Process $Process -Stage 'cleanup-query'} catch {$errors.Add($_.Exception)}
    if($null -eq $active -or $active -gt 0){
        try {$Process.TerminateJob(1)} catch {$errors.Add($_.Exception)}
    }
    try {
        if(-not $Process.WaitForExit(10000)){throw 'Owned candidate did not terminate.'}
        $deadline=[DateTime]::UtcNow.AddSeconds(10)
        while((Get-ExtensionsJobActiveProcesses -Process $Process -Stage 'cleanup-wait') -gt 0 -and [DateTime]::UtcNow -lt $deadline){Start-Sleep -Milliseconds 100}
        if((Get-ExtensionsJobActiveProcesses -Process $Process -Stage 'cleanup-final') -gt 0){throw 'Owned Job has live descendants.'}
    } catch {$errors.Add($_.Exception)}
    try {$Process.Dispose()} catch {$errors.Add($_.Exception)}
    try {
        if(-not $Process.DesktopClosed){throw 'Owned private desktop handle did not close.'}
    } catch {$errors.Add($_.Exception)}
    if($errors.Count -eq 1){throw $errors[0]}
    if($errors.Count -gt 1){throw [AggregateException]::new('Owned extensions candidate cleanup had multiple failures.',$errors.ToArray())}
}

function Stop-ExtensionsFixture {
    # The fixture is outside the candidate Job and must be stopped, waited for, logged and released independently; all failures must be kept.
    # @author kongweiguang
    param([Parameter(Mandatory)]$Fixture,$StdoutTask,$StderrTask,[string]$Base)
    $errors=[Collections.Generic.List[Exception]]::new()
    $hasExited=$false
    try {$hasExited=[bool]$Fixture.HasExited} catch {}
    if(-not $hasExited){
        try {$Fixture.Kill()} catch {$errors.Add($_.Exception)}
    }
    $exited=$false
    try {
        $exited=[bool]$Fixture.WaitForExit(10000)
        if(-not $exited){throw 'Owned fixture did not stop.'}
    } catch {$errors.Add($_.Exception)}
    if($exited){
        try {
            if($null -ne $StdoutTask){$StdoutTask.GetAwaiter().GetResult()|Set-Content -LiteralPath (Join-Path $Base 'fixture.stdout.log') -Encoding utf8}
        } catch {$errors.Add($_.Exception)}
        try {
            if($null -ne $StderrTask){$StderrTask.GetAwaiter().GetResult()|Set-Content -LiteralPath (Join-Path $Base 'fixture.stderr.log') -Encoding utf8}
        } catch {$errors.Add($_.Exception)}
    }
    try {$Fixture.Dispose()} catch {$errors.Add($_.Exception)}
    if($errors.Count -eq 1){throw $errors[0]}
    if($errors.Count -gt 1){throw [AggregateException]::new('Owned extensions fixture cleanup had multiple failures.',$errors.ToArray())}
}

function Assert-ExtensionsFixtureLogs {
    # The real network log must prove only JSON catalog reads; any minisig request means the client is still verifying signatures,
    # conflicting with the current contract that the catalog only serves JSON, so the fixture flow cannot count as passing.
    # @author kongweiguang
    param([Parameter(Mandatory)][string]$Base)
    $catalogRequests=0
    foreach($name in @('fixture.stdout.log','fixture.stderr.log')){
        $path=Join-Path $Base $name
        if(-not (Test-Path -LiteralPath $path -PathType Leaf)){throw "Missing fixture log: $name"}
        $text=[IO.File]::ReadAllText($path)
        if($text -match '(?i)minisig'){throw "Fixture log contains a signature request: $name"}
        $catalogRequests+=([regex]::Matches($text,'fixture GET /catalog\.json(?:\s|$)')).Count
    }
    if($catalogRequests -lt 1){throw 'Fixture logs contain no catalog JSON request.'}
}

function Initialize-ExtensionsLauncher {
    # Share the verified background launcher and first-thread-suspended Job binding; differences are limited to the command and the distinct type name.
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
    $old='--native-acceptance --output-dir '
    $new='--plugin-extensions-acceptance --local-package " + QuoteArgument(Environment.GetEnvironmentVariable("KERMINAL_PLUGIN_EXTENSIONS_PACKAGE")) + " --output-dir '
    if($source.Split($old).Count -ne 2){throw 'Native launcher command changed.'}
    $source=$source.Replace($old,$new).Replace('Kerminal.NativeDesktopAcceptance','Kerminal.PluginExtensionsAcceptance')
    . ([scriptblock]::Create($source))
}

$executable=(Resolve-Path -LiteralPath $ExecutablePath).Path
$package=(Resolve-Path -LiteralPath $LocalPackagePath).Path
$base=[IO.Path]::GetFullPath($OutputDirectory)
$repositoryRoot=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
if(Test-Path -LiteralPath $base){throw 'Output root must not exist.'}
[void][IO.Directory]::CreateDirectory($base)
$candidate=Assert-ExtensionsDigest -Value ((Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant()) -Field 'candidate'
$packageHash=Assert-ExtensionsDigest -Value ((Get-FileHash -LiteralPath $package -Algorithm SHA256).Hash.ToLowerInvariant()) -Field 'localPackage'
$names=@('KERMINAL_PLUGIN_EXTENSIONS_PACKAGE','KERMINAL_PLUGIN_EXTENSIONS_DESKTOP','KERMINAL_PLUGIN_CATALOG_URL','KERMINAL_ACCEPTANCE_THEME')
$previous=@{}
foreach($name in $names){$previous[$name]=[Environment]::GetEnvironmentVariable($name,'Process')}
$process=$null; $fixture=$null; $fixtureOutput=$null; $fixtureError=$null; $receipts=@(); $failure=$null
try {
    $start=[Diagnostics.ProcessStartInfo]::new()
    $start.FileName=$PythonPath
    $start.UseShellExecute=$false
    $start.CreateNoWindow=$true
    $start.RedirectStandardOutput=$true
    $start.RedirectStandardError=$true
    $start.ArgumentList.Add((Join-Path $PSScriptRoot 'plugin-extensions-fixture.py'))
    $start.ArgumentList.Add('--ready')
    $start.ArgumentList.Add((Join-Path $base 'fixture-ready.json'))
    $fixture=[Diagnostics.Process]::Start($start)
    $fixtureOutput=$fixture.StandardOutput.ReadToEndAsync()
    $fixtureError=$fixture.StandardError.ReadToEndAsync()
    $deadline=[DateTime]::UtcNow.AddSeconds(15)
    while(-not (Test-Path -LiteralPath (Join-Path $base 'fixture-ready.json'))){
        if($fixture.HasExited){throw "Fixture exited: $($fixtureError.GetAwaiter().GetResult())"}
        if([DateTime]::UtcNow -gt $deadline){throw 'Fixture startup timed out.'}
        Start-Sleep -Milliseconds 100
    }
    $ready=Get-Content -LiteralPath (Join-Path $base 'fixture-ready.json') -Raw|ConvertFrom-Json
    $catalogUrl=Get-ExtensionsStrictString -Value $ready.url -Field 'fixture.url'
    $catalogHash=Assert-ExtensionsDigest -Value $ready.catalogSha256 -Field 'fixture.catalogSha256'
    if($catalogUrl -cnotmatch '^http://127\.0\.0\.1:\d{1,5}/catalog\.json$'){throw 'Fixture URL is not a loopback catalog.'}
    [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_EXTENSIONS_PACKAGE',$package,'Process')
    [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_CATALOG_URL',$catalogUrl,'Process')
    Initialize-ExtensionsLauncher
    Initialize-ExtensionsNativeEvidence
    foreach($currentTheme in $(if($Theme -ceq 'all'){@('light','dark','system')}else{@($Theme)})){
        $output=Join-Path $base $currentTheme
        if(Test-Path -LiteralPath $output){throw "Per-theme output already exists: $currentTheme"}
        $desktop='KerminalRail-settings-'+[Guid]::NewGuid().ToString('N')
        # Resample the input desktop before each launch, avoiding misjudging a legitimate receipt as candidate isolation failure if the user switches desktops midway.
        $inputDesktop=[Kerminal.PluginExtensionsAcceptance.NativeEvidence]::InputDesktop()
        if([string]::IsNullOrWhiteSpace($inputDesktop) -or $desktop.Equals($inputDesktop,[StringComparison]::OrdinalIgnoreCase)){throw 'The fresh acceptance desktop is not independent of input.'}
        [Environment]::SetEnvironmentVariable('KERMINAL_ACCEPTANCE_THEME',$currentTheme,'Process')
        [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_EXTENSIONS_DESKTOP',$desktop,'Process')
        $stderrPath=Join-Path $base "$currentTheme.stderr.log"
        $process=[Kerminal.PluginExtensionsAcceptance.NativeDesktopLauncher]::Start($executable,$repositoryRoot,$output,(Join-Path $base "$currentTheme.stdout.log"),$stderrPath,$desktop,1200,800)
        if($process.ProcessId -le 0 -or $process.DesktopName -cne $desktop){throw 'The launch handle does not belong to this private desktop.'}
        if(-not $process.WaitForExit([uint32]($TimeoutSeconds*1000))){throw "Extensions acceptance timed out: $currentTheme"}
        $exitCode=$process.GetExitCode()
        if($exitCode -ne 0){throw "Extensions acceptance failed: $currentTheme; exitCode=$exitCode; stderr=$stderrPath"}
        $reportPath=Join-Path $output 'report.json'
        if(-not (Test-Path -LiteralPath $reportPath -PathType Leaf)){throw "Extensions acceptance did not write report.json: $currentTheme; stderr=$stderrPath"}
        $report=Get-Content -LiteralPath $reportPath -Raw|ConvertFrom-Json
        $dimensions=Assert-ExtensionsAcceptanceReport -Report $report -ProcessId $process.ProcessId -Candidate $candidate -PackageHash $packageHash -Theme $currentTheme -Desktop $desktop -InputDesktop $inputDesktop
        $frames=@()
        # Wide and narrow window screenshots compute pixel size from their own real logical viewport; one 1200x800
        # expected value must not cover all stages, otherwise narrow-window evidence would pass with wrong dimensions.
        $narrowDimensions=Get-ExtensionsFrameDimensions -Viewport $report.narrow.viewport -Scale $report.scaleFactor -Stage 'narrow' -ExpectedWidth 700.0 -ExpectedHeight 800.0
        $phasePlan=@(
            @{Phase='catalog';Dimensions=$dimensions},
            @{Phase='source-dialog';Dimensions=$dimensions},
            @{Phase='selection';Dimensions=$dimensions},
            @{Phase='catalog-permissions';Dimensions=$dimensions},
            @{Phase='permissions';Dimensions=$dimensions},
            @{Phase='pending-restart';Dimensions=$dimensions},
            @{Phase='unified-list';Dimensions=$dimensions},
            @{Phase='builtin-expanded';Dimensions=$dimensions},
            @{Phase='builtin-collapsed';Dimensions=$dimensions},
            @{Phase='narrow-list';Dimensions=$narrowDimensions},
            @{Phase='narrow-detail';Dimensions=$narrowDimensions},
            @{Phase='narrow-list-returned';Dimensions=$narrowDimensions}
        )
        foreach($phase in $phasePlan){
            $png=Read-ExtensionsPngEvidence -Path (Join-Path $output "$($phase.Phase).png")
            Assert-ExtensionsFrameDimensions -Evidence $png -Expected $phase.Dimensions -Phase $phase.Phase
            $frames+=[pscustomobject]@{Phase=$phase.Phase;Width=$png.Width;Height=$png.Height;ViewportWidth=$phase.Dimensions.ViewportWidth;ViewportHeight=$phase.Dimensions.ViewportHeight;IdatBytes=$png.IdatBytes;Sha256=$png.Sha256}
        }
        $deadline=[DateTime]::UtcNow.AddSeconds(10)
        while((Get-ExtensionsJobActiveProcesses -Process $process -Stage 'normal-wait') -gt 0 -and [DateTime]::UtcNow -lt $deadline){Start-Sleep -Milliseconds 100}
        $jobActive=Get-ExtensionsJobActiveProcesses -Process $process -Stage 'normal-final'
        if($jobActive -ne 0){throw 'Candidate left live Job members after normal shutdown.'}
        $processId=$process.ProcessId
        $process.Dispose()
        if(-not $process.DesktopClosed){throw 'Owned private desktop handle did not close.'}
        $process=$null
        $receipts+=[pscustomobject]@{
            Theme=$currentTheme;ProcessId=$processId;Report="$currentTheme/report.json";ExitCode=$exitCode
            NormalExitJobMembers=$jobActive;JobScope='owned-kill-on-close-job-members-only';NonJobProcessesProven=$false
            DesktopName=$desktop;InputDesktopName=$inputDesktop;DesktopHandleClosed=$true;DesktopHandleScope='candidate-owned-handle-only'
            FrameDimensions=$dimensions;NarrowFrameDimensions=$narrowDimensions;Frames=$frames
        }
    }
    if((Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant() -cne $candidate -or (Get-FileHash -LiteralPath $package -Algorithm SHA256).Hash.ToLowerInvariant() -cne $packageHash){throw 'Candidate or package changed during acceptance.'}
    [pscustomobject]@{
        SchemaVersion=1;CandidateSha256=$candidate;LocalPackageSha256=$packageHash;CatalogSha256=$catalogHash
        Runs=$receipts
        IsolationEvidence='candidate-win32-thread-snapshot';IndependentDesktopResample=$false
        FrameEvidenceValidation='png-structure-crc-and-dimensions';FrameFeaturePixelsChecked=$false;SystemComposition='not-observed'
        ShutdownScope='composition-resources-only';RuntimeShutdownObserved=$false
        JobScope='owned-kill-on-close-job-members-only';NonJobProcessesProven=$false;DesktopHandleScope='candidate-owned-handle-only'
        FixtureCleanupScope='finally-owned-process-handle';RunnerForcedKillProven=$false
        NativeImeTested=$false;DpiSwitchTested=$false;SleepResumeTested=$false
    }|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $base 'acceptance-report.json') -Encoding utf8
}
catch {
    $failure=$_
    throw
}
finally {
    $cleanupErrors=[Collections.Generic.List[Exception]]::new()
    if($null -ne $process){
        try {Stop-ExtensionsOwnedProcess -Process $process} catch {$cleanupErrors.Add($_.Exception)}
    }
    if($null -ne $fixture){
        try {Stop-ExtensionsFixture -Fixture $fixture -StdoutTask $fixtureOutput -StderrTask $fixtureError -Base $base} catch {$cleanupErrors.Add($_.Exception)}
    }
    # Only require the network log when acceptance itself succeeded and the fixture actually started; failure paths keep the original cause first.
    if($null -eq $failure -and $null -ne $fixture){
        try {Assert-ExtensionsFixtureLogs -Base $base} catch {$cleanupErrors.Add($_.Exception)}
    }
    foreach($name in $names){
        try {[Environment]::SetEnvironmentVariable($name,$previous[$name],'Process')} catch {$cleanupErrors.Add($_.Exception)}
    }
    if($cleanupErrors.Count -gt 0){
        $all=[Collections.Generic.List[Exception]]::new()
        if($null -ne $failure){$all.Add($failure.Exception)}
        foreach($error in $cleanupErrors){
            if($error -is [AggregateException]){
                foreach($inner in $error.Flatten().InnerExceptions){$all.Add($inner)}
            } else {$all.Add($error)}
        }
        if($all.Count -eq 1){throw $all[0]}
        $message=if($null -ne $failure){'Acceptance and owned-resource cleanup both failed.'}else{'Owned-resource cleanup failed after acceptance.'}
        throw [AggregateException]::new($message,$all.ToArray())
    }
}
