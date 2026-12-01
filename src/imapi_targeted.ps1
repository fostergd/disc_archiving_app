$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
$inputSpec = Get-Content -LiteralPath $env:DAS_TARGET_INPUT -Raw -Encoding UTF8 | ConvertFrom-Json
function Read-Selected([string]$root, [string]$archive) {
    $path = $root
    try {
        foreach ($part in $archive.Split('/')) {
            if ($part -eq '.' -or $part -eq '..' -or $part.Length -eq 0 -or $part.IndexOfAny([IO.Path]::GetInvalidFileNameChars()) -ge 0) { throw 'Unsafe archive path' }
            $path = [IO.Path]::Combine($path,$part)
            $attrs = [IO.File]::GetAttributes($path)
            if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) { throw 'Redirected archive entry' }
        }
        $stream = [IO.File]::Open($path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
        try {
            $bytes = $stream.Length
            $sha = [Security.Cryptography.SHA256]::Create()
            try { $hash = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-','') }
            finally { $sha.Dispose() }
            if ($stream.Position -ne $bytes -or $stream.Length -ne $bytes) { throw 'File length changed during read' }
            return @{status='measured';bytes=$bytes;sha256=$hash;detail=$null}
        } finally { $stream.Dispose() }
    } catch {
        $errorObject = $_.Exception
        while ($null -ne $errorObject.InnerException) { $errorObject = $errorObject.InnerException }
        $state = 'read_error'
        if ($errorObject -is [IO.FileNotFoundException] -or $errorObject -is [IO.DirectoryNotFoundException]) { $state = 'missing' }
        return @{status=$state;bytes=$null;sha256=$null;detail=$errorObject.Message}
    }
}
$result = $null
if ($env:DAS_TARGET_MODE -eq 'image') {
    $image = $env:DAS_TARGET_VALUE
    if ($image.StartsWith('\\?\UNC\')) { $image = '\\' + $image.Substring(8) }
    elseif ($image.StartsWith('\\?\')) { $image = $image.Substring(4) }
    if ((Get-DiskImage -ImagePath $image).Attached) { throw 'Image already mounted; refusing to detach an existing mount' }
    $mounted = $false
    try {
        $disk = Mount-DiskImage -ImagePath $image -StorageType ISO -Access ReadOnly -PassThru
        $mounted = $true
        $volumes = @()
        for ($i = 0; $i -lt 30; $i++) {
            $volumes = @($disk | Get-Volume | Where-Object { $_.DriveLetter })
            if ($volumes.Count -gt 0) { break }
            Start-Sleep -Seconds 1
        }
        if ($volumes.Count -ne 1 -or $volumes[0].FileSystem -ne 'UDF' -or $volumes[0].FileSystemLabel -cne $inputSpec.label) { throw 'Mounted image volume identity mismatch' }
        $root = [string]$volumes[0].DriveLetter + ':\'
        $result = Read-Selected $root $inputSpec.archive
        $after = @(Get-DiskImage -ImagePath $image | Get-Volume | Where-Object { $_.DriveLetter })
        if ($after.Count -ne 1 -or ([string]$after[0].DriveLetter + ':\') -ne $root -or $after[0].FileSystem -ne 'UDF' -or $after[0].FileSystemLabel -cne $inputSpec.label) { throw 'Mounted image volume changed' }
    } finally {
        if ($mounted) { Dismount-DiskImage -ImagePath $image -ErrorAction Stop | Out-Null }
    }
} elseif ($env:DAS_TARGET_MODE -eq 'disc') {
    $rec = $null
    try {
        $rec = New-Object -ComObject IMAPI2.MsftDiscRecorder2
        $rec.InitializeDiscRecorder($env:DAS_TARGET_VALUE)
        $paths = @($rec.VolumePathNames | Where-Object { $_ -match '^[A-Za-z]:\\$' })
        if ($paths.Count -ne 1) { throw 'Expected one recorder drive-letter path' }
        $root = [string]$paths[0]
        $drive = New-Object System.IO.DriveInfo($root)
        if ($drive.DriveType -ne [IO.DriveType]::CDRom -or -not $drive.IsReady -or $drive.DriveFormat -ne 'UDF' -or $drive.VolumeLabel -cne $inputSpec.label) { throw 'Inserted disc volume identity mismatch' }
        $result = Read-Selected $root $inputSpec.archive
        $afterPaths = @($rec.VolumePathNames | Where-Object { $_ -match '^[A-Za-z]:\\$' })
        $after = New-Object System.IO.DriveInfo($root)
        if ($afterPaths.Count -ne 1 -or $afterPaths[0] -ine $root -or -not $after.IsReady -or $after.DriveFormat -ne 'UDF' -or $after.VolumeLabel -cne $inputSpec.label) { throw 'Recorder volume changed' }
    } finally {
        if ($null -ne $rec) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($rec) }
    }
} else { throw 'Unknown selected-file mode' }
$result | ConvertTo-Json -Compress
