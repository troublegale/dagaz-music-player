param(
    [ValidateSet('Pairing','RealServer','ServerPlayback','ServerOffline','DownloadRecovery','LibraryRetention','Offline','Playback','ScreenLock','Headset','LibraryEditor','CrossEditor','Handoff','CrossDevice','HandoffFailure','HandoffReplay','Metro','StreamRecovery')][string]$Phase='Pairing',
    [string]$MetroWifiAdb,
    [switch]$Listen
)
$ErrorActionPreference='Stop'
if($Listen -and $Phase -ne 'CrossDevice'){throw 'Listening requires the CrossDevice phase'}
$repoRoot=(Resolve-Path -LiteralPath "$PSScriptRoot/../..").Path
$adb=(Resolve-Path -LiteralPath "$repoRoot/.tools/android/platform-tools/adb.exe").Path
$fixture=(Resolve-Path -LiteralPath "$repoRoot/.superpowers/sdd/2026-11-18-dagaz-music-player-plan").Path
function Invoke-Adb {
    & $adb @args
    if($LASTEXITCODE -ne 0){throw 'ADB command failed'}
}
if($MetroWifiAdb){
    if($Phase -ne 'Metro' -or $MetroWifiAdb -notmatch '^\d+\.\d+\.\d+\.\d+:\d+$'){throw 'Metro Wi-Fi mode needs a wireless ADB endpoint'}
    $usbSerial=Invoke-Adb shell getprop ro.serialno
    $wifiSerial=& $adb -s $MetroWifiAdb shell getprop ro.serialno
    if($LASTEXITCODE -ne 0 -or !$usbSerial -or $usbSerial -ne $wifiSerial){throw 'USB and wireless ADB must reach the same phone'}
}
function Invoke-Tests([string]$Classes,[int]$Count,[hashtable]$Extra=@{}) {
    $instrumentArgs=@('shell','am','instrument','-w','-r','-e','class',$Classes)
    foreach($entry in $Extra.GetEnumerator()){$instrumentArgs+=@('-e',$entry.Key,$entry.Value)}
    $instrumentArgs+='io.dagaz.player.test/androidx.test.runner.AndroidJUnitRunner'
    $result=Invoke-Adb @instrumentArgs
    $result | Set-Content -LiteralPath "$fixture/android-$Phase-instrumentation.log"
    if($Classes -match '#([A-Za-z0-9_]+)$'){$result | Set-Content -LiteralPath "$fixture/android-$Phase-$($Matches[1])-instrumentation.log"}
    $result | Out-Host
    if(($result -join "`n") -match 'INSTRUMENTATION_STATUS_CODE: -(3|4)\b'){throw 'Android tests were skipped; the existing personal connection was preserved'}
    if(($result -join "`n") -match 'INSTRUMENTATION_STATUS_CODE: -(1|2)\b'){throw 'Android reported a test failure or crash'}
    if(($result -join "`n") -notmatch "OK \($Count tests?\)"){throw 'Android instrumentation did not pass'}
}
function Invoke-RetentionMutation([string]$Command) {
    $mutation=Join-Path $fixture android-retention.apply
    Set-Content -LiteralPath $mutation -Value $Command
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while(([string](Get-Content -LiteralPath $mutation -Raw)).Trim() -ne 'done'){
        if($process.HasExited -or $timer.Elapsed.TotalSeconds -gt 20){throw "Test fixture could not complete $Command"}
        Start-Sleep -Milliseconds 200
    }
}
function Ensure-DebugApk([string]$Package,[string]$Apk) {
    $installed=& $adb shell pm path $Package
    if($LASTEXITCODE -eq 0 -and @($installed).Count -eq 1 -and $installed -match '^package:(/[^\s]+\.apk)$'){
        $remoteFile=$Matches[1]
        $remoteHash=& $adb shell sha256sum $remoteFile
        if($LASTEXITCODE -eq 0 -and ($remoteHash -split '\s+')[0] -eq (Get-FileHash -LiteralPath $Apk -Algorithm SHA256).Hash){
            Write-Output "Identical APK already installed for $Package"
            return
        }
    }
    # Push-install succeeds on Poco where streaming installation is rejected.
    Invoke-Adb install --no-streaming -r -t $Apk
}
& "$PSScriptRoot/gradlew.bat" -p $PSScriptRoot testDebugUnitTest assembleDebug assembleDebugAndroidTest lintDebug
if($LASTEXITCODE -ne 0){throw 'Android build/tests/lint failed'}
Ensure-DebugApk 'io.dagaz.player' "$PSScriptRoot/app/build/outputs/apk/debug/app-debug.apk"
Ensure-DebugApk 'io.dagaz.player.test' "$PSScriptRoot/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk"
if($Phase -eq 'Pairing') {
    Invoke-Tests 'io.dagaz.player.PairingTest,io.dagaz.player.ConnectionScreenTest' 2
    return
}
if($Phase -eq 'Playback') {
    Invoke-Tests 'io.dagaz.player.PlaybackServiceTest' 9
    return
}
if($Phase -eq 'Offline'){Invoke-Tests 'io.dagaz.player.OfflineTest' 5;return}
if($Phase -eq 'Handoff'){Invoke-Tests 'io.dagaz.player.DeviceHandoffTest' 1;return}
if($Phase -in @('ScreenLock','Headset')) {
    $manual=if($Phase -eq 'ScreenLock'){'lock'}else{'headset'}
    Invoke-Tests 'io.dagaz.player.PlaybackServiceTest#libraryAndBackgroundPlayback' 1 @{manual=$manual}
    return
}
$env:DAGAZ_ANDROID_FIXTURE_DIR=$fixture
$ready=Join-Path $fixture 'android-fixture.json'
$finished=Join-Path $fixture 'android-fixture.finished'
foreach($file in @($ready,$finished)){if(Test-Path -LiteralPath $file){Remove-Item -LiteralPath $file}}
$cargoCommand=Get-Command cargo.exe -ErrorAction SilentlyContinue
$cargo=if($cargoCommand){$cargoCommand.Source}else{Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe'}
if(!(Test-Path -LiteralPath $cargo)){throw 'Rust Cargo is required for the real-server fixture'}
& $cargo test -p dagaz-server --test android_pairing --no-run
if($LASTEXITCODE -ne 0){throw 'Rust Android fixture build failed'}
$previousMediaFlag=$env:DAGAZ_ANDROID_MEDIA
$previousWindowsExe=$env:DAGAZ_CROSS_DEVICE_WINDOWS_EXE
$previousMetroFlag=$env:DAGAZ_ANDROID_METRO
$previousDownloadFlag=$env:DAGAZ_ANDROID_DOWNLOAD_RECOVERY
$previousRetentionFlag=$env:DAGAZ_ANDROID_LIBRARY_RETENTION
$previousEditorFlag=$env:DAGAZ_ANDROID_CROSS_EDITOR
try {
    if($Phase -in @('ServerPlayback','ServerOffline','DownloadRecovery','LibraryRetention','CrossDevice','HandoffFailure','HandoffReplay','Metro','StreamRecovery')){$env:DAGAZ_ANDROID_MEDIA='1'}else{Remove-Item Env:DAGAZ_ANDROID_MEDIA -ErrorAction SilentlyContinue}
    if($Phase -eq 'DownloadRecovery'){$env:DAGAZ_ANDROID_DOWNLOAD_RECOVERY='1'}else{Remove-Item Env:DAGAZ_ANDROID_DOWNLOAD_RECOVERY -ErrorAction SilentlyContinue}
    if($Phase -eq 'LibraryRetention'){$env:DAGAZ_ANDROID_LIBRARY_RETENTION='1'}else{Remove-Item Env:DAGAZ_ANDROID_LIBRARY_RETENTION -ErrorAction SilentlyContinue}
    if($Phase -eq 'CrossEditor'){$env:DAGAZ_ANDROID_CROSS_EDITOR='1'}else{Remove-Item Env:DAGAZ_ANDROID_CROSS_EDITOR -ErrorAction SilentlyContinue}
    if($Phase -eq 'Metro'){
        $env:DAGAZ_ANDROID_METRO=if($MetroWifiAdb){'wifi'}else{'1'}
    }elseif($Phase -eq 'StreamRecovery'){
        $env:DAGAZ_ANDROID_METRO='stream'
    }elseif($Phase -eq 'HandoffFailure'){
        $env:DAGAZ_ANDROID_METRO='handoff-failure'
    }elseif($Phase -eq 'HandoffReplay'){
        $env:DAGAZ_ANDROID_METRO='handoff-replay'
    }else{
        Remove-Item Env:DAGAZ_ANDROID_METRO -ErrorAction SilentlyContinue
    }
    if($Phase -in @('CrossDevice','HandoffFailure','HandoffReplay','Metro')){
        & $cargo build -p dagaz-windows --features ui
        if($LASTEXITCODE -ne 0){throw 'Windows client build failed'}
        $metadata=& $cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
        $env:DAGAZ_CROSS_DEVICE_WINDOWS_EXE=Join-Path $metadata.target_directory 'debug/dagaz-windows.exe'
    }else{
        Remove-Item Env:DAGAZ_CROSS_DEVICE_WINDOWS_EXE -ErrorAction SilentlyContinue
    }
    $process=Start-Process -FilePath $cargo -ArgumentList @('test','-p','dagaz-server','--test','android_pairing','--','--ignored','--nocapture') -WorkingDirectory $repoRoot -WindowStyle Hidden -RedirectStandardOutput "$fixture/a1-server-fixture.log" -RedirectStandardError "$fixture/a1-server-fixture-build.log" -PassThru
}finally{
    $env:DAGAZ_ANDROID_MEDIA=$previousMediaFlag
    $env:DAGAZ_CROSS_DEVICE_WINDOWS_EXE=$previousWindowsExe
    $env:DAGAZ_ANDROID_METRO=$previousMetroFlag
    $env:DAGAZ_ANDROID_DOWNLOAD_RECOVERY=$previousDownloadFlag
    $env:DAGAZ_ANDROID_LIBRARY_RETENTION=$previousRetentionFlag
    $env:DAGAZ_ANDROID_CROSS_EDITOR=$previousEditorFlag
}
$timer=[Diagnostics.Stopwatch]::StartNew()
while(!(Test-Path -LiteralPath $ready)) {
    if($process.HasExited){throw 'Rust Android fixture failed; see ignored fixture logs'}
    if($timer.Elapsed.TotalSeconds -gt 120){throw 'Rust Android fixture did not become ready'}
    Start-Sleep -Milliseconds 200
}
$settings=Get-Content -LiteralPath $ready -Raw | ConvertFrom-Json
$serverUri=[Uri]$settings.url
if($serverUri.Host -ne '127.0.0.1'){throw 'Fixture must be loopback'}
$port=$serverUri.Port
$passed=$false
$linked=$false
try {
    if($MetroWifiAdb){
        & $adb -s $MetroWifiAdb reverse "tcp:$port" "tcp:$port"
        if($LASTEXITCODE -ne 0){throw 'Could not set up the Wi-Fi tunnel'}
    }else{
        Invoke-Adb reverse "tcp:$port" "tcp:$port"
    }
    $linked=$true
    if($Phase -eq 'DownloadRecovery'){
        $extra=@{server_url=$settings.url;fixture_nonce=[guid]::NewGuid().ToString()}
        $setup=$extra.Clone()
        $setup.pairing_code=$settings.code
        $setup.playlist_id=$settings.playlist_id
        $setup.track_id=$settings.track_id
        $setup.alias_track_id=$settings.alias_track_id
        $setup.prefix_bytes=[string]$settings.prefix_bytes
        Invoke-Tests 'io.dagaz.player.ServerOfflineTest#interruptPlaylistDownload' 1 $setup
        Invoke-Adb reverse --remove "tcp:$port"
        $linked=$false
        Invoke-Adb shell am force-stop io.dagaz.player
        Invoke-Tests 'io.dagaz.player.ServerOfflineTest#inspectInterruptedDownloadOffline' 1 $extra
        Invoke-Adb shell am force-stop io.dagaz.player
        Invoke-Adb reverse "tcp:$port" "tcp:$port"
        $linked=$true
        Set-Content -LiteralPath (Join-Path $fixture android-download.resume) -Value 'resume'
        Invoke-Tests 'io.dagaz.player.ServerOfflineTest#resumeInterruptedDownload' 1 $extra
    }elseif($Phase -in @('ServerOffline','LibraryRetention')){
        $nonce=[guid]::NewGuid().ToString()
        Invoke-Tests 'io.dagaz.player.ServerOfflineTest#downloadFixture' 1 @{server_url=$settings.url;pairing_code=$settings.code;album_id=$settings.album_id;playlist_id=$settings.playlist_id;fixture_nonce=$nonce}
        $extra=@{server_url=$settings.url;fixture_nonce=$nonce}
        if($Phase -eq 'LibraryRetention'){
            Invoke-Adb shell am force-stop io.dagaz.player
            Invoke-RetentionMutation 'delete-track'
            $extra.deleted_track_id=$settings.track_id
            Invoke-Tests 'io.dagaz.player.ServerOfflineTest#refreshExpiredLibraryAndPlaylist' 1 $extra
            Invoke-Adb shell am force-stop io.dagaz.player
            Invoke-RetentionMutation 'delete-playlist'
            Invoke-Tests 'io.dagaz.player.ServerOfflineTest#syncDeletedPlaylist' 1 $extra
            Invoke-Adb shell am force-stop io.dagaz.player
        }
        Invoke-Adb reverse --remove "tcp:$port"
        $linked=$false
        Invoke-Tests 'io.dagaz.player.ServerOfflineTest#coldStartWithoutServer' 1 $extra
    }elseif($Phase -eq 'StreamRecovery'){
        Invoke-Tests 'io.dagaz.player.ServerPlaybackTest#recoversStreamOnSamePhone' 1 @{server_url=$settings.url;pairing_code=$settings.code;track_id=$settings.track_id}
    }elseif($Phase -in @('CrossDevice','HandoffFailure','HandoffReplay','Metro')){
        $scenario=if($MetroWifiAdb){'MetroWifi'}elseif($Listen){'CrossDeviceListen'}else{$Phase}
        $extra=@{server_url=$settings.url;pairing_code=$settings.code;track_id=$settings.track_id;windows_device_id=$settings.windows_device_id;playback_scenario=$scenario}
        if($Phase -eq 'HandoffFailure'){$extra.observer_code=$settings.observer_code}
        Invoke-Tests 'io.dagaz.player.ServerPlaybackTest#transfersBetweenWindowsAndAndroid' 1 $extra
    }elseif($Phase -eq 'LibraryEditor'){
        Invoke-Tests 'io.dagaz.player.SafUploadTest#expiredUploadCanRestartAfterRebindingWithoutSelectingFileAgain,io.dagaz.player.SafUploadTest#multipleUrisResumeWithoutFilesystemPath' 2 @{server_url=$settings.url;pairing_code=$settings.code}
    }elseif($Phase -eq 'CrossEditor'){
        Invoke-Tests 'io.dagaz.player.SafUploadTest#uploadsAndEditsAlongsideWindows' 1 @{server_url=$settings.url;pairing_code=$settings.code}
    }elseif($Phase -eq 'ServerPlayback'){
        Invoke-Tests 'io.dagaz.player.ServerPlaybackTest#playsRealServerQualitiesAndOriginalAlias' 1 @{server_url=$settings.url;pairing_code=$settings.code;track_id=$settings.track_id;alias_track_id=$settings.alias_track_id}
    }else{Invoke-Tests 'io.dagaz.player.ServerPairingTest' 1 @{server_url=$settings.url;pairing_code=$settings.code}}
    $passed=$true
} finally {
    Set-Content -LiteralPath $finished -Value $(if($passed){'ok'}else{'failed'})
    if($linked -and ((Invoke-Adb reverse --list) -match "\btcp:$port\s+tcp:$port\s*$")){
        Invoke-Adb reverse --remove "tcp:$port"
    }
}
if(!$process.WaitForExit(15000)){throw 'Rust fixture did not finish cleanup'}
if($process.ExitCode -ne 0){throw 'Rust fixture reported failure'}
