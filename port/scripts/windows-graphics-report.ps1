# Windows PowerShell 5.1 or later. Run as a normal user, even after a reboot:
#   .\windows-graphics-report.ps1                 # last 14 days
#   .\windows-graphics-report.ps1 -Days 30
# Reads local Windows logs and current graphics driver versions only. Does
# not launch NTSCRT, change settings, write files or upload anything.
# Review the printed summary before sharing it. It omits event messages,
# computer/user names, paths, dump files and other applications' names.
# Times are Windows event timestamps in UTC. Reports can be delayed, and
# Kernel-Power 41 is recorded on the next boot. Neither a nearby event nor
# an empty report proves what caused a freeze.

param([ValidateRange(1, 90)][int]$Days = 14)

function Get-NtscrtEventSummary($Record) {
    $id = [int]$Record.Id
    $provider = $Record.ProviderName
    switch ("$provider/$id") {
        'Display/4101' { return 'Display 4101 - driver stopped responding and recovered' }
        'Microsoft-Windows-Resource-Exhaustion-Detector/2004' {
            $line = 'Resource-Exhaustion-Detector 2004 - low virtual memory'
            $info = ([xml]$Record.ToXml()).Event.UserData.MemoryExhaustionInfo
            foreach ($entry in $info.ProcessInfo.ChildNodes) {
                if ($entry.Name -eq 'ntscrt.exe' -and $entry.CommitCharge -match '^[0-9]{1,18}\z') {
                    $line += ' NTSCRT commit={0} MiB' -f ([long]$entry.CommitCharge -shr 20)
                }
            }
            return $line
        }
        'EventLog/6008' { return 'EventLog 6008 - unexpected shutdown' }
    }
    if ($provider -eq 'Microsoft-Windows-WHEA-Logger') { return "WHEA-Logger $id - hardware event (level $($Record.Level))" }
    if ($provider -in 'nvlddmkm','amdkmdag','amdwddmg','igfx','igfxn','Microsoft-Windows-DxgKrnl') {
        return "$provider $id - graphics event (level $($Record.Level))"
    }

    # Read structured fields, independent of the system's display language.
    $fields = @{}
    foreach ($item in ([xml]$Record.ToXml()).Event.EventData.Data) {
        if ($item.Name) { $fields[$item.Name] = $item.InnerText }
    }
    switch ("$provider/$id") {
        'Microsoft-Windows-Kernel-Power/86' {
            $line = 'Kernel-Power 86 - critical thermal shutdown'
            if ($fields.ShutdownTime -match '^([0-9-]{10}T[0-9:]{8})(?:\.[0-9]+)?Z\z') { $line += " $($Matches[1])Z" }
            return $line
        }
        'Microsoft-Windows-Kernel-Power/41' {
            $line = 'Kernel-Power 41 - unclean restart'
            $code = [uint32]0
            if ([uint32]::TryParse($fields.BugcheckCode, [ref]$code)) {
                $line += ' bugcheck=0x{0:X8}' -f $code
            }
            if ($fields.LongPowerButtonPressDetected -eq 'true' -or $fields.PowerButtonTimestamp -match '^[1-9][0-9]*$') {
                $line += ' power-button recorded'
            }
            return $line
        }
        'Microsoft-Windows-WER-SystemErrorReporting/1001' {
            $line = 'WER-SystemErrorReporting 1001 - bugcheck'
            if ($fields.param1 -match '^(0x[0-9a-f]{1,8})\b') { $line += " $($Matches[1])" }
            return $line
        }
        'Windows Error Reporting/1001' {
            if ($fields.EventName -in 'LiveKernelEvent','BlueScreen') {
                $line = "WER 1001 - $($fields.EventName)"
                if ($fields.P1 -match '^(?:0x)?([0-9a-f]{1,8})\z') { $line += " 0x$($Matches[1])" }
                return $line
            }
            if ($fields.P1 -eq 'ntscrt.exe') { return 'WER 1001 - NTSCRT' }
        }
        'Application Error/1000' {
            if ($Record.Properties[0].Value -eq 'ntscrt.exe') {
                $line = 'Application Error 1000 - NTSCRT crash'
                if ($fields.ExceptionCode -match '^(?:0x)?([0-9a-f]{8})\z') { $line += " 0x$($Matches[1])" }
                return $line
            }
        }
        'Application Hang/1002' {
            if ($Record.Properties[0].Value -eq 'ntscrt.exe') { return 'Application Hang 1002 - NTSCRT' }
        }
    }
}

function Get-NtscrtHistory($Log, $Group, $Filter) {
    # Separate limits so a flood of corrected hardware events cannot hide
    # a shutdown. The Windows event log returns newest records first.
    $ms = [long][TimeSpan]::FromDays($Days).TotalMilliseconds
    $query = "*[System[TimeCreated[timediff(@SystemTime) <= $ms] and ($Filter)]]"
    try {
        Get-WinEvent -LogName $Log -FilterXPath $query -ErrorAction Stop | ForEach-Object {
            $summary = Get-NtscrtEventSummary $_
            if ($summary) { '{0:yyyy-MM-dd HH:mm:ss}Z  {1}' -f $_.TimeCreated.ToUniversalTime(), $summary }
        } | Select-Object -First 25
    } catch {
        if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound*') { "Unavailable - $Group" }
    }
}

"NTSCRT graphics report - Windows build $([Environment]::OSVersion.Version.Build)"
try {
    Get-CimInstance Win32_VideoController -Property Name,DriverVersion -ErrorAction Stop | ForEach-Object {
        $model = if ($_.Name -match '^[a-z0-9 ()+.,_-]{1,100}\z') { $_.Name } else { 'Graphics adapter' }
        $version = if ($_.DriverVersion -match '^[0-9.]{1,32}\z') { $_.DriverVersion } else { 'unknown' }
        "$model - driver $version"
    }
} catch { 'Unavailable - graphics drivers' }

"Last $Days days in UTC, up to 25 recent entries per group"
$history = @(
    Get-NtscrtHistory System 'power, memory and display' 'EventID=41 or EventID=86 or EventID=1001 or EventID=2004 or EventID=4101 or EventID=6008'
    Get-NtscrtHistory System 'hardware' "Provider[@Name='Microsoft-Windows-WHEA-Logger']"
    Get-NtscrtHistory System 'graphics warnings and errors' "Level<=3 and (Provider[@Name='nvlddmkm'] or Provider[@Name='amdkmdag'] or Provider[@Name='amdwddmg'] or Provider[@Name='igfx'] or Provider[@Name='igfxn'] or Provider[@Name='Microsoft-Windows-DxgKrnl'])"
    Get-NtscrtHistory Application 'Windows error reports and NTSCRT' 'EventID=1000 or EventID=1001 or EventID=1002'
)
if ($history.Count) { $history | Sort-Object } else { 'No matching Windows events found.' }
