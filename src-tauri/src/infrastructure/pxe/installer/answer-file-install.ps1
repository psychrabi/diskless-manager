    # Windows reads the answer file during its first boot. The boot reporter
    # stays disabled until the cleanup service has removed the file, so an image
    # that still holds the password never passes verification.
    $Panther = Join-Path $WindowsRoot 'Windows\Panther'
    $SetupScripts = Join-Path $WindowsRoot 'Windows\Setup\Scripts'
    New-Item -ItemType Directory -Path $Panther, $SetupScripts -Force | Out-Null
    $AnswerXml = New-Object System.Xml.XmlDocument
    $AnswerXml.LoadXml([Text.Encoding]::UTF8.GetString($AnswerFile))
    $AnswerAccount = $AnswerXml.GetElementsByTagName('LocalAccount').Item(0).Item('Name').InnerText
    $AnswerAutoLogon = [int]($AnswerXml.GetElementsByTagName('AutoLogon').Count -gt 0)
    @'
@@ANSWER_FILE_CLEANUP@@
'@ | Set-Content -LiteralPath (Join-Path $SetupScripts 'diskless-answer-cleanup.ps1') -Encoding Ascii
    Run 'reg.exe' @('load','HKLM\DM_ANSWER_SYSTEM',"${WindowsRoot}Windows\System32\config\SYSTEM")
    try {
        $Machine = [Microsoft.Win32.Registry]::LocalMachine
        $AnswerHive = $Machine.OpenSubKey('DM_ANSWER_SYSTEM')
        try { $ControlSets = @($AnswerHive.GetSubKeyNames() | Where-Object { $_ -match '^ControlSet\d{3}$' }) } finally { $AnswerHive.Dispose() }
        $Prepared = 0
        foreach ($Set in $ControlSets) {
            $ReporterKey = $Machine.OpenSubKey("DM_ANSWER_SYSTEM\$Set\Services\DisklessManagerReporter", $true)
            if (-not $ReporterKey) { continue }
            try { $ReporterKey.SetValue('Start', 4, [Microsoft.Win32.RegistryValueKind]::DWord) } finally { $ReporterKey.Dispose() }
            $CleanupKey = $Machine.CreateSubKey("DM_ANSWER_SYSTEM\$Set\Services\DisklessAnswerCleanup")
            try {
                # PowerShell is not a service program. cmd starts it on its own,
                # so it keeps running after the service manager gives up on cmd.
                $CleanupKey.SetValue('ImagePath', '%SystemRoot%\System32\cmd.exe /c start "" /b %SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File %SystemRoot%\Setup\Scripts\diskless-answer-cleanup.ps1', [Microsoft.Win32.RegistryValueKind]::ExpandString)
                $CleanupKey.SetValue('DisplayName', 'Diskless Manager answer file cleanup')
                $CleanupKey.SetValue('ObjectName', 'LocalSystem')
                $CleanupKey.SetValue('Type', 16, [Microsoft.Win32.RegistryValueKind]::DWord)
                $CleanupKey.SetValue('Start', 2, [Microsoft.Win32.RegistryValueKind]::DWord)
                $CleanupKey.SetValue('ErrorControl', 0, [Microsoft.Win32.RegistryValueKind]::DWord)
                $CleanupKey.SetValue('Account', $AnswerAccount)
                $CleanupKey.SetValue('AutoLogon', $AnswerAutoLogon, [Microsoft.Win32.RegistryValueKind]::DWord)
            } finally { $CleanupKey.Dispose() }
            $Prepared++
        }
        if ($Prepared -eq 0) { throw 'The installed Windows has no boot reporter to hold back until the answer file is removed' }
    } finally { [GC]::Collect(); Run 'reg.exe' @('unload','HKLM\DM_ANSWER_SYSTEM') }
    [IO.File]::WriteAllBytes((Join-Path $Panther 'unattend.xml'), $AnswerFile)
    $AnswerFile = $null
    $AnswerXml = $null
