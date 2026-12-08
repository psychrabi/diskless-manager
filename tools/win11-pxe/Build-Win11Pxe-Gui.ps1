#Requires -Version 7.0
#Requires -PSEdition Core
param([string]$BuilderPath)

function New-BuildStartInfo {
    param([string]$ScriptPath, [hashtable]$Options)

    # A child PowerShell can splat arrays and switches with their original types.
    $json = @{ ScriptPath = $ScriptPath; Options = $Options } | ConvertTo-Json -Compress -Depth 5
    $payload = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($json))
    $command = @"
`$ErrorActionPreference = "Stop"
`$request = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$payload')) | ConvertFrom-Json -AsHashtable
`$options = `$request.Options
& `$request.ScriptPath @options
exit `$LASTEXITCODE
"@
    $info = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSHOME 'pwsh.exe'))
    foreach ($arg in @('-NoLogo', '-NoProfile', '-NonInteractive', '-EncodedCommand',
            [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command)))) {
        $info.ArgumentList.Add($arg)
    }
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.WorkingDirectory = Split-Path -LiteralPath $ScriptPath
    $info.Environment['NO_COLOR'] = '1'
    return $info
}

if (-not $IsWindows) { throw 'Run this GUI in PowerShell 7 on Windows.' }
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[Windows.Forms.Application]::EnableVisualStyles()

$form = [Windows.Forms.Form]@{
    Text = 'Windows 11 PXE Image Builder'
    StartPosition = 'CenterScreen'
    Size = [Drawing.Size]::new(850, 720)
    MinimumSize = [Drawing.Size]::new(690, 650)
    Font = [Drawing.Font]::new('Segoe UI', 10)
    AutoScaleMode = 'Font'
}
$layout = [Windows.Forms.TableLayoutPanel]@{
    Dock = 'Fill'; Padding = [Windows.Forms.Padding]::new(16); ColumnCount = 3
}
$null = $layout.ColumnStyles.Add([Windows.Forms.ColumnStyle]::new('Absolute', 145))
$null = $layout.ColumnStyles.Add([Windows.Forms.ColumnStyle]::new('Percent', 100))
$null = $layout.ColumnStyles.Add([Windows.Forms.ColumnStyle]::new('Absolute', 95))
$form.Controls.Add($layout)

function Add-Row {
    param([string]$Label, [Windows.Forms.Control]$Control, [Windows.Forms.Control]$Action)
    $row = $layout.RowCount
    $layout.RowCount++
    $null = $layout.RowStyles.Add([Windows.Forms.RowStyle]::new('AutoSize'))
    $layout.Controls.Add([Windows.Forms.Label]@{ Text = $Label; AutoSize = $true; Anchor = 'Left' }, 0, $row)
    $Control.Dock = 'Fill'
    $Control.AccessibleName = $Label
    $layout.Controls.Add($Control, 1, $row)
    if ($Action) {
        $Action.Dock = 'Fill'
        $layout.Controls.Add($Action, 2, $row)
    } else {
        $layout.SetColumnSpan($Control, 2)
    }
}

function Add-FileRow {
    param([string]$Label, [string]$Filter, [string]$Initial = '', [switch]$Save, [switch]$Multiple)
    $field = [Windows.Forms.TextBox]@{ Text = $Initial }
    $browse = [Windows.Forms.Button]@{ Text = 'Browse…'; AccessibleName = "Browse for $Label" }
    $browse.Add_Click({
        $dialog = if ($Save) { [Windows.Forms.SaveFileDialog]::new() } else { [Windows.Forms.OpenFileDialog]::new() }
        try {
            $dialog.Filter = $Filter
            if ($Save) {
                $dialog.DefaultExt = 'vhdx'
                $dialog.OverwritePrompt = $false
            } else {
                $dialog.Multiselect = [bool]$Multiple
            }
            if ($dialog.ShowDialog($form) -eq 'OK') {
                $field.Text = if ($Multiple) { $dialog.FileNames -join [Environment]::NewLine } else { $dialog.FileName }
            }
        } finally { $dialog.Dispose() }
    }.GetNewClosure())
    Add-Row $Label $field $browse
    return $field
}

$builder = Add-FileRow 'Builder script' 'PowerShell script (*.ps1)|*.ps1' $BuilderPath
$iso = Add-FileRow 'Windows ISO' 'Windows ISO (*.iso)|*.iso'
$output = Add-FileRow 'Output VHDX' 'Virtual disk (*.vhdx)|*.vhdx' -Save
$index = [Windows.Forms.NumericUpDown]@{ Minimum = 1; Maximum = 2147483647; Value = 6 }
$size = [Windows.Forms.NumericUpDown]@{ Minimum = 1; Maximum = 65536; Value = 128 }
Add-Row 'Image index' $index
Add-Row 'Disk size (GiB)' $size
$driverMode = [Windows.Forms.ComboBox]@{ DropDownStyle = 'DropDownList' }
$driverMode.Items.AddRange(@('Use image drivers', 'Use local INF packages', 'Download catalog drivers'))
$driverMode.SelectedIndex = 0
Add-Row 'NIC drivers' $driverMode
$drivers = Add-FileRow 'Local INF paths' 'Driver INF (*.inf)|*.inf' -Multiple
$drivers.Multiline = $true
$drivers.Height = 58
$drivers.ScrollBars = 'Vertical'
$layout.GetControlFromPosition(2, $layout.GetRow($drivers)).Enabled = $false
$drivers.Enabled = $false
$driverMode.Add_SelectedIndexChanged({
    $local = $driverMode.SelectedIndex -eq 1
    $drivers.Enabled = $local
    $layout.GetControlFromPosition(2, $layout.GetRow($drivers)).Enabled = $local
})
$graphics = [Windows.Forms.ComboBox]@{ DropDownStyle = 'DropDownList' }
$graphics.Items.AddRange(@('None', 'Intel', 'AMD', 'NVIDIA', 'All'))
$graphics.SelectedIndex = 0
Add-Row 'Graphics drivers' $graphics
$adapters = [Windows.Forms.TextBox]::new()
Add-Row 'Boot NIC GUIDs' $adapters
$tip = [Windows.Forms.ToolTip]::new()
$tip.SetToolTip($adapters, 'Optional. Separate adapter GUIDs from this Windows host with commas.')
$updates = [Windows.Forms.CheckBox]@{ Text = 'Apply cumulative updates'; AutoSize = $true }
Add-Row 'Updates' $updates
$start = [Windows.Forms.Button]@{ Text = 'Build image'; AutoSize = $true }
$status = [Windows.Forms.Label]@{ Text = 'Choose the builder, ISO, and output file.'; AutoSize = $true }
Add-Row 'Status' $status $start

$log = [Windows.Forms.TextBox]@{
    Multiline = $true; ReadOnly = $true; ScrollBars = 'Both'; WordWrap = $false
    Dock = 'Fill'; Font = [Drawing.Font]::new('Consolas', 10); AccessibleName = 'Build output'
}
$row = $layout.RowCount
$layout.RowCount++
$null = $layout.RowStyles.Add([Windows.Forms.RowStyle]::new('Percent', 100))
$layout.Controls.Add($log, 0, $row)
$layout.SetColumnSpan($log, 3)

$timer = [Windows.Forms.Timer]@{ Interval = 100 }
$run = @{ Process = $null }
$start.Add_Click({
    try {
        $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
        if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
            throw 'Restart PowerShell as Administrator, then reopen this GUI.'
        }
        $scriptFile = Get-Item -LiteralPath $builder.Text -ErrorAction Stop
        $isoFile = Get-Item -LiteralPath $iso.Text -ErrorAction Stop
        if ($scriptFile.PSIsContainer -or $scriptFile.Name -ine 'build_win11pxe.ps1') { throw 'Select build_win11pxe.ps1 from your lan-ipxe checkout.' }
        if ($isoFile.PSIsContainer -or $isoFile.Extension -ine '.iso') { throw 'Select a Windows ISO file.' }
        $destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($output.Text)
        if ([IO.Path]::GetExtension($destination) -ine '.vhdx' -or -not [IO.Directory]::Exists([IO.Path]::GetDirectoryName($destination))) {
            throw 'Choose a .vhdx output path in an existing folder.'
        }
        $options = @{
            IsoPath = $isoFile.FullName; OutPath = $destination
            ImageIndex = [int]$index.Value; SizeBytes = [long]$size.Value * 1GB
        }
        if ($driverMode.SelectedIndex -eq 1) {
            $paths = @($drivers.Lines | ForEach-Object { $_.Trim() } | Where-Object { $_ })
            if (!$paths.Count) { throw 'Select at least one local INF or enter an extracted driver folder.' }
            $options.DriverPath = @($paths | ForEach-Object { (Get-Item -LiteralPath $_ -ErrorAction Stop).FullName })
        }
        if ($driverMode.SelectedIndex -eq 2) { $options.Drivers = $true }
        if ($graphics.SelectedIndex -gt 0) { $options.GraphicsDrivers = $graphics.SelectedItem }
        if ($updates.Checked) { $options.Updates = $true }
        if ($adapters.Text.Trim()) { $options.BootAdapterGuid = @($adapters.Text.Split(',').Trim()) }

        if ([IO.File]::Exists($destination) -and
            [Windows.Forms.MessageBox]::Show($form, "Replace this image if the build succeeds?`n$destination", $form.Text, 'YesNo', 'Warning', 'Button2') -ne 'Yes') { return }

        $info = New-BuildStartInfo $scriptFile.FullName $options
        $log.Clear()
        $run.Process = [Diagnostics.Process]::Start($info)
        $run.Readers = @($run.Process.StandardOutput, $run.Process.StandardError)
        $run.Pending = @($run.Readers[0].ReadLineAsync(), $run.Readers[1].ReadLineAsync())
        $start.Enabled = $false
        $status.Text = 'Building…'
        $timer.Start()
    } catch {
        $status.Text = 'Build could not start.'
        [void][Windows.Forms.MessageBox]::Show($form, $_.Exception.Message, $form.Text, 'OK', 'Error')
    }
})

$timer.Add_Tick({
    for ($i = 0; $i -lt $run.Readers.Count; $i++) {
        for ($lineCount = 0; $lineCount -lt 100 -and $run.Pending[$i] -and $run.Pending[$i].IsCompleted; $lineCount++) {
            try {
                $line = $run.Pending[$i].GetAwaiter().GetResult()
                if ($null -eq $line) { $run.Pending[$i] = $null; break }
                $log.AppendText("$line`r`n")
                $run.Pending[$i] = $run.Readers[$i].ReadLineAsync()
            } catch {
                $log.AppendText("Could not read build output: $($_.Exception.Message)`r`n")
                $run.Readers[$i].Dispose()
                $run.Pending[$i] = $null
            }
        }
    }
    if ($run.Process.HasExited -and !$run.Pending[0] -and !$run.Pending[1]) {
        $timer.Stop()
        $code = $run.Process.ExitCode
        $run.Process.Dispose()
        $run.Process = $null
        $start.Enabled = $true
        $status.Text = if ($code -eq 0) { 'Build finished. See the report path in the output.' } else { "Build failed (exit $code). See the output." }
    }
})

$form.Add_FormClosing({
    param($sender, $eventArgs)
    if ($run.Process) {
        $eventArgs.Cancel = $true
        [void][Windows.Forms.MessageBox]::Show($form, 'Wait for the builder to finish detaching the disk before closing.', $form.Text)
    }
})
try { [void]$form.ShowDialog() } finally { $timer.Dispose(); $tip.Dispose(); $form.Dispose() }
