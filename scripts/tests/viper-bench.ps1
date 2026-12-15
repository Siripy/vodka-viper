$ErrorActionPreference = 'Stop'
$work = Join-Path ([IO.Path]::GetTempPath()) "viper-bench-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $frame = 'INFO times between presents over {0} frames: shortest 1.0 ms, median {1}, 95th percentile 30.0, 99th {2}, longest {3}; change from one to the next: median 1.0 ms, 95th percentile 2.0, largest 3.0; total interval {4} us'
    $card = "INFO the card's time by what ran (LARP_CARD_TIMES), per frame over {0} frames: graphics queue {1} ms in 2 kinds, compute queue 1.00 ms in 1 kinds, 0.0 marks not taken (list full); the heaviest as ms a frame (stretches a frame, the longest stretch in ms): draws: ps 12 + vs 34 {2} (3.0, 1.250); rays 2.000 (1.0, 2.500); the draws of all pipelines by their last stage's program (the pixel program where there is one), the heaviest thirty of 1 as ms a frame: ps 12 9.000"
    $log = Join-Path $work 'launcher.log'
    @(
        ($frame -f 5000, '2.0', '3.0', '900.0', 10000000)      # a menu, before the window
        ($card -f 5000, '1.00', '0.500')
        ($frame -f 100, '20.0', '40.0', '50.0', 5000000)
        ($card -f 100, '10.00', '4.000')
        ($frame -f 300, '20.0', '40.0', '60.0', 5000000)
        ($card -f 300, '14.00', '8.000')
        'INFO long frames: 3 of 300: shader pipelines 2, the game itself 1'
        'INFO steady frame rate: the screen refreshes 59.940 times a second, each frame stays for 2 of them'
        'INFO compute shaders run as two halves: 12, with 30 group barriers and 45 left out as not needed'
    ) | Set-Content -LiteralPath $log -Encoding UTF8
    & (Join-Path $PSScriptRoot '../viper-bench.ps1') -Log $log -Seconds 10 -Mode profile -Name test -OutputDirectory $work
    $report = Get-Content -Raw -LiteralPath (Get-ChildItem $work -Filter 'viper-profile-*.txt').FullName
    foreach ($expected in @('400 frames', 'Average FPS: 40.0', 'Typical FPS: 50.0', 'Slowest 1% FPS: 25.0', 'Longest frame: 60.0 ms',
        'graphics queue 13.00 ms', '7.000  draws: ps 12 + vs 34', '2.000  rays', 'Long frames: 3 (shader pipelines 2, the game itself 1)', 'each frame stays for 2 of them', 'two halves: 12, with 30 group barriers and 45 left out')) {
        if (-not $report.Contains($expected)) { throw "Missing '$expected' in:`n$report" }
    }
    Write-Host 'viper-bench tests passed.'
} finally { Remove-Item -Recurse -Force -LiteralPath $work }
