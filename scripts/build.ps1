param([switch]$SkipBuild)
. "$PSScriptRoot/env.ps1"
. "$PSScriptRoot/package-runtime.ps1"
# Windows PowerShell 5.1 does not load ZIP support automatically.
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$utf8NoBom = [Text.UTF8Encoding]::new($false)
$buildClock = [Diagnostics.Stopwatch]::StartNew()
function Write-BuildStage([string]$Message) {
    Write-Host ('[{0:mm\:ss}] {1}' -f $buildClock.Elapsed, $Message)
}
$work = $null
Push-Location $projectRoot
try {
    # dist is disposable build output. Validate its boundary before removing anything.
    $dist = [IO.Path]::GetFullPath((Join-Path $projectRoot 'dist'))
    Write-BuildStage "Cleaning output directory: $dist"
    if ([IO.Path]::GetDirectoryName($dist) -ne [IO.Path]::GetFullPath($projectRoot)) {
        throw 'Invalid dist path.'
    }
    if (Test-Path -LiteralPath $dist) {
        $distItem = Get-Item -LiteralPath $dist -Force
        if (!$distItem.PSIsContainer -or ($distItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'dist must be a regular directory, not a link.'
        }
        # Do not follow junctions or symbolic links outside the output directory.
        $directories = [Collections.Generic.Stack[string]]::new()
        $directories.Push($dist)
        while ($directories.Count -gt 0) {
            foreach ($entry in Get-ChildItem -LiteralPath $directories.Pop() -Force) {
                if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                    throw "Cannot clean dist containing a link: $($entry.FullName)"
                }
                if ($entry.PSIsContainer) { $directories.Push($entry.FullName) }
            }
        }
        foreach ($entry in Get-ChildItem -LiteralPath $dist -Force) {
            $entryPath = [IO.Path]::GetFullPath($entry.FullName)
            if ([IO.Path]::GetDirectoryName($entryPath) -ne $dist) { throw 'Invalid cleanup path.' }
            Remove-Item -LiteralPath $entryPath -Recurse -Force
        }
    } else {
        New-Item -ItemType Directory -Path $dist | Out-Null
    }
    Write-Output "Clean output directory: $dist"
    if (!$SkipBuild) {
        Write-BuildStage 'Building updater...'
        cargo build --release --locked --no-default-features --bin frame-library-updater
        if ($LASTEXITCODE -ne 0) { throw 'Updater build failed.' }
        Write-BuildStage 'Building application...'
        cargo build --release --locked --bin video-management
        if ($LASTEXITCODE -ne 0) { throw 'Release build failed.' }
    }
    Write-BuildStage 'Reading package metadata...'
    $packageMetadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot read application version.' }
    $version = ($packageMetadata.packages | Where-Object name -EQ 'video-management').version
    if (!$version) { throw 'Application version was not found.' }
    $releaseDirectory = Join-Path $packageMetadata.target_directory 'release'
    Write-BuildStage 'Checking executable versions...'
    foreach ($program in @('video-management.exe', 'frame-library-updater.exe')) {
        $result = Invoke-PackageTool -FilePath (Join-Path $releaseDirectory $program) -ToolArguments @('--version') `
            -Operation "Check version: $program" -TimeoutSeconds 10
        if ($result.Stdout.Trim() -ne $version) { throw "Binary version does not match Cargo.toml: $program" }
    }
    $baseName = "FrameLibrary-$version-windows-x64"
    # Keep file enumeration, native dependency inspection, hashes and ZIP I/O
    # off the NAS. Only copy complete results to dist at the end.
    $workRoot = [IO.Path]::GetFullPath((Join-Path $packageMetadata.target_directory 'package-staging'))
    if ($workRoot.StartsWith('\\') -or
        [IO.DriveInfo]::new([IO.Path]::GetPathRoot($workRoot)).DriveType -eq [IO.DriveType]::Network) {
        throw 'Packaging staging directory must be on a local drive.'
    }
    $work = Join-Path $workRoot ([guid]::NewGuid().ToString('N'))
    $bundle = Join-Path $work $baseName
    Write-BuildStage "Preparing local package: $bundle"
    New-Item -ItemType Directory -Path $bundle | Out-Null
    Copy-Item -LiteralPath (Join-Path $releaseDirectory 'video-management.exe') -Destination $bundle -Force
    Copy-Item -LiteralPath (Join-Path $releaseDirectory 'frame-library-updater.exe') -Destination $bundle -Force
    $vswhere=Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    $vsRoot=& $vswhere -latest -products '*' -property installationPath
    Copy-PlaybackRuntime -GStreamerRoot $gstRoot -Bundle $bundle -VsRoot $vsRoot
    Copy-Item -LiteralPath (Join-Path $projectRoot 'README.md') -Destination $bundle -Force
    Copy-Item -LiteralPath (Join-Path $projectRoot 'api') -Destination $bundle -Recurse
    Copy-Item -LiteralPath (Join-Path $projectRoot 'design.md') -Destination $bundle -Force
    Copy-Item -LiteralPath (Join-Path $projectRoot 'VALIDATION.md') -Destination $bundle -Force
    $licenses=Join-Path $bundle 'licenses'
    Write-BuildStage 'Collecting third-party licenses...'
    New-Item -ItemType Directory -Force -Path $licenses | Out-Null
    $fontLicense = Join-Path $licenses 'source-han-sans-2.005'
    New-Item -ItemType Directory -Force -Path $fontLicense | Out-Null
    Copy-Item -LiteralPath (Join-Path $projectRoot 'assets/fonts/LICENSE.txt'), (Join-Path $projectRoot 'assets/fonts/README.md') -Destination $fontLicense -Force
    $metadata=cargo metadata --locked --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot enumerate dependency licenses.' }
    $notice=@('# Third-party components', '', 'GStreamer runtime: 1.28.8 (MSVC x64), dynamically linked.', 'Official binaries: https://gstreamer.freedesktop.org/data/pkg/windows/1.28.8/msvc/', 'Corresponding sources and build recipes: https://gitlab.freedesktop.org/gstreamer/cerbero/-/tree/1.28.8', 'GStreamer sources: https://gstreamer.freedesktop.org/src/', 'Microsoft Visual C++ Redistributable runtime libraries are included using the app-local deployment files provided by Visual Studio.', '', 'The runtime ships its component licenses under share/licenses. Rust dependency notices follow.', '')
    $notice += @('Bundled font: Source Han Sans CN 2.005 (Regular and Bold), embedded in video-management.exe.', 'Source: https://github.com/adobe-fonts/source-han-sans/tree/2.005R/SubsetOTF/CN', 'License: SIL Open Font License 1.1; see licenses/source-han-sans-2.005/LICENSE.txt and README.md.', '')
    foreach ($package in $metadata.packages) {
        if (!$package.source -and $package.name -notin @('iced_wgpu','iced_winit','iced_video_player')) { continue }
        $notice+="- $($package.name) $($package.version): $($package.license) | $($package.repository)"
        $packageRoot=Split-Path -Parent $package.manifest_path
        $texts=Get-ChildItem -LiteralPath $packageRoot -File | Where-Object Name -Match '^(LICENSE|LICENCE|COPYING|NOTICE|UNLICENSE)'
        if ($texts) {
            $dest=Join-Path $licenses "$($package.name)-$($package.version)"
            New-Item -ItemType Directory -Force -Path $dest | Out-Null
            $texts | Copy-Item -Destination $dest -Force
        }
    }
    [IO.File]::WriteAllLines((Join-Path $bundle 'THIRD_PARTY.md'), [string[]]$notice, $utf8NoBom)
    # Build only from this new staging directory, never from a user's portable installation.
    # Every enumerated file is below this absolute prefix; this also works on .NET Framework.
    $bundlePrefix = $bundle + [IO.Path]::DirectorySeparatorChar
    Write-BuildStage 'Hashing package files...'
    $files = @(Get-ChildItem -LiteralPath $bundle -Recurse -File | Sort-Object FullName | ForEach-Object {
        @{ path = $_.FullName.Substring($bundlePrefix.Length).Replace('\', '/');
           size = $_.Length; sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
    })
    $releaseJson = @{ product='FrameLibrary'; version=$version; platform='windows-x64'; files=$files } |
        ConvertTo-Json -Depth 6
    [IO.File]::WriteAllText((Join-Path $bundle 'release.json'), $releaseJson, $utf8NoBom)
    $zip = Join-Path $work "$baseName.zip"
    Get-ChildItem -LiteralPath $licenses -Recurse -File | Where-Object LastWriteTime -LT ([datetime]'1980-01-01') | ForEach-Object { $_.LastWriteTime=[datetime]'1980-01-01' }
    # Use explicit ZIP paths: .NET Framework's CreateFromDirectory can emit backslashes.
    Write-BuildStage 'Compressing ZIP archive...'
    $zipArchive = [IO.Compression.ZipFile]::Open($zip, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($entry in Get-ChildItem -LiteralPath $bundle -Recurse) {
            $entryPath = $entry.FullName.Substring($bundlePrefix.Length).Replace('\', '/')
            if ($entry.PSIsContainer) {
                if ([IO.Directory]::GetFileSystemEntries($entry.FullName).Length -eq 0) {
                    $null = $zipArchive.CreateEntry("$entryPath/")
                }
            } else {
                $null = [IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                    $zipArchive, $entry.FullName, $entryPath, [IO.Compression.CompressionLevel]::Optimal)
            }
        }
    } finally { $zipArchive.Dispose() }
    Write-BuildStage 'Hashing ZIP archive...'
    $hash=Get-FileHash -LiteralPath $zip -Algorithm SHA256
    Set-Content -LiteralPath "$zip.sha256" -Value "$($hash.Hash.ToLowerInvariant())  $([IO.Path]::GetFileName($zip))" -Encoding ascii
    $manifest = Join-Path $work "$baseName.update.json"
    $updateJson = @{ product='FrameLibrary'; version=$version; platform='windows-x64'; archive=[IO.Path]::GetFileName($zip);
       size=(Get-Item -LiteralPath $zip).Length; sha256=$hash.Hash.ToLowerInvariant() } |
        ConvertTo-Json
    [IO.File]::WriteAllText($manifest, $updateJson, $utf8NoBom)
    Write-BuildStage 'Copying completed package to dist...'
    # Publish the update manifest only after all package files and the ZIP are
    # copied. Consumers ignore unfinished ZIPs without a complete manifest.
    Copy-PackageDirectory -Source $work -Destination $dist -Operation 'Copy completed package to dist' `
        -ExcludePatterns @("$baseName.update.json")
    $manifestTemporary = Join-Path $dist "$baseName.update.json.tmp"
    Copy-Item -LiteralPath $manifest -Destination $manifestTemporary
    $manifest = Join-Path $dist "$baseName.update.json"
    Move-Item -LiteralPath $manifestTemporary -Destination $manifest
    $zip = Join-Path $dist "$baseName.zip"
    $published = Join-Path $dist $baseName
    Write-BuildStage 'Package complete.'
    Write-Output "SHA256: $($hash.Hash.ToLowerInvariant())"
    Write-Output "Portable application: $published"
    Write-Output "Archive: $zip"
    Write-Output "Update manifest: $manifest"
} finally {
    try {
        if ($work -and (Test-Path -LiteralPath $work)) {
            $resolvedWork = [IO.Path]::GetFullPath($work)
            if ([IO.Path]::GetDirectoryName($resolvedWork) -ne $workRoot -or
                [IO.Path]::GetFileName($resolvedWork) -notmatch '^[a-f0-9]{32}$' -or
                ((Get-Item -LiteralPath $resolvedWork -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'Invalid local staging cleanup path.'
            }
            Remove-Item -LiteralPath $resolvedWork -Recurse -Force
        }
    } finally { Pop-Location }
}
