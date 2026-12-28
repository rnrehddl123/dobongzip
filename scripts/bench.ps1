# Measures how fast the engine compresses, extracts and tests seven kinds of data, and how much it writes to the disk for that.
# scripts\bench.ps1 [-Rounds 3] [-Kinds zip,7z] [-Cases logs,small] [-Level best] [-Password secret] [-Csv before.csv]
# Once through everything takes about a minute or two, and much longer with a password or a high level. For deciding whether a change
# has made something faster, take -Rounds 3 or more, before and after it, while the computer has nothing else to do.
# 7z.dll does all of the compressing. For the full version, $env:DZ_CODEC_PATH has to be the path of target\codec\release\dz_codec.dll.
# The data is made anew each time in %TEMP%\dz-bench, always the same, and deleted afterwards. Only the programs come from this
# Windows, so numbers of "programs" can only be compared on the same computer. The small program that does the measuring uses the
# engine as it is now, stays in %TEMP%\dz-bench-tool for the next time, and does not touch the target folder.
#
# "logical" is what the process has written altogether, temporary files included. "physical" is what has reached the disk with
# %TEMP% on it, whoever wrote it: a build or an update at the same time shows up in there with all that it writes. It is only there
# if Windows counts that.
[CmdletBinding(PositionalBinding = $false)]
param(
    # The time is the median of so many. What is written is measured in the first round.
    [ValidateRange(1, 99)][int]$Rounds = 1,
    [ValidateSet('zip', '7z')][string[]]$Kinds = @('zip', '7z'),
    [ValidateSet('backup', 'logs', 'programs', 'packed', 'small', 'large', 'video')][string[]]$Cases = @('backup', 'logs', 'programs', 'packed', 'small', 'large', 'video'),
    # The names of the program. The first one is what it takes unless somebody chooses another.
    [ValidateSet('auto', 'store', 'fast', 'normal', 'high', 'best')][string]$Level = 'auto',
    # Encrypts the archives with AES-256.
    [string]$Password = '',
    # Also writes the numbers into a file, for comparing them with others.
    [string]$Csv = ''
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$repo = (Resolve-Path "$PSScriptRoot\..").ProviderPath
$temp = [IO.Path]::GetTempPath().TrimEnd('\')
$data, $project = "$temp\dz-bench", "$temp\dz-bench-tool"
if ($Csv) { $Csv = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Csv) }

$manifest = @"
[package]
name = "dz-bench"
version = "0.0.0"
edition = "2021"

[dependencies]
dz-engine = { path = "$($repo.Replace('\', '/'))/crates/engine" }

[profile.release]
opt-level = 3
lto = "thin"
codegen-units = 1

# It belongs to no other one.
[workspace]
"@

$source = @'
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions as FileOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use dz_engine::create::{create, test, CreateOptions, Kind, Level};
use dz_engine::extract::{extract, ExtractOptions, Layout};
use dz_engine::{Archive, OpenOptions};

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    operations: [u64; 3],
    /// Read, written and other.
    bytes: [u64; 3],
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetProcessIoCounters(process: *mut c_void, counters: *mut IoCounters) -> i32;
}

fn written() -> u64 {
    let mut counters = IoCounters::default();
    assert!(unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut counters) } != 0);
    counters.bytes[1]
}

/// The same numbers every time.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() >> 16) as usize % limit
    }

    fn noise(&mut self, size: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(size + 8);
        while data.len() < size {
            data.extend(self.next().to_le_bytes());
        }
        data.truncate(size);
        data
    }

    fn words(&mut self) -> Vec<String> {
        (0..4000).map(|_| (0..2 + self.below(9)).map(|_| (b'a' + self.below(26) as u8) as char).collect()).collect()
    }

    /// Some words are far more common than others, as everywhere.
    fn word<'a>(&mut self, words: &'a [String]) -> &'a str {
        let share = self.below(1 << 20) as f64 / (1 << 20) as f64;
        &words[(share.powi(3) * words.len() as f64) as usize]
    }

    /// Lines that look a little like a program.
    fn code(&mut self, words: &[String], size: usize) -> Vec<u8> {
        let mut text = String::with_capacity(size + 100);
        while text.len() < size {
            for _ in 0..self.below(4) {
                text.push_str("    ");
            }
            let (a, b, c) = (self.word(words), self.word(words), self.word(words));
            text += &match self.below(4) {
                0 => format!("let {a} = {b}.{c}({});\n", self.below(100)),
                1 => format!("fn {a}({b}: &{c}) -> usize {{\n"),
                2 => format!("// {a} {b} {c} {}\n", self.word(words)),
                _ => "}\n".to_string(),
            };
        }
        text.into_bytes()
    }

    fn log(&mut self, words: &[String], out: &mut impl Write, size: usize) {
        let (mut done, mut time) = (0, 1_700_000_000_000u64);
        while done < size {
            time += self.below(400) as u64;
            let level = ["INFO", "INFO", "INFO", "DEBUG", "WARN", "ERROR"][self.below(6)];
            let line = format!(
                "{time} [{level}] worker-{} {}.{}: {} {} took {} ms, id={:016x}\n",
                self.below(16), self.word(words), self.word(words), self.word(words), self.word(words), self.below(5000), self.next()
            );
            out.write_all(line.as_bytes()).unwrap();
            done += line.len();
        }
    }
}

fn put(path: PathBuf, data: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn make(case: &str, folder: &Path) {
    let mut dice = Dice(0x00D0_B0E6_5A11 + case.len() as u64);
    let words = dice.words();
    fs::create_dir_all(folder).unwrap();
    match case {
        // Five copies of the same source, a little different each time.
        "backup" => {
            let mut files: Vec<Vec<u8>> = (0..800).map(|_| { let size = 1000 + dice.below(12_000); dice.code(&words, size) }).collect();
            for copy in 1..=5 {
                for (number, data) in files.iter().enumerate() {
                    put(folder.join(format!("backup-{copy}/part-{}/{number}.rs", number % 30)), data);
                }
                for _ in 0..30 {
                    let changed = dice.below(files.len());
                    files[changed] = dice.code(&words, 6000);
                }
            }
        }
        "logs" => (1..=3).for_each(|number| {
            let mut out = BufWriter::new(File::create(folder.join(format!("server-{number}.log"))).unwrap());
            dice.log(&words, &mut out, 12 << 20);
            out.flush().unwrap();
        }),
        "programs" => {
            let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
            let mut found: Vec<PathBuf> = fs::read_dir(system).unwrap().flatten().map(|e| e.path()).collect();
            found.retain(|path| path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")));
            found.sort();
            let mut size = 0;
            for path in found {
                let length = path.metadata().map_or(0, |m| m.len());
                if size < 40 << 20 && (64 << 10..8 << 20).contains(&length) {
                    if let Ok(data) = fs::read(&path) {
                        put(folder.join(path.file_name().unwrap()), &data);
                        size += length;
                    }
                }
            }
        }
        // Nothing can be gained from most of it.
        "packed" => {
            for (extension, count) in [("jpg", 60), ("zip", 20), ("bin", 10)] {
                for number in 0..count {
                    let size = (512 << 10) + dice.below(1 << 20);
                    let data = dice.noise(size);
                    put(folder.join(format!("{extension}/{number}.{extension}")), &data);
                }
            }
            (0..20).for_each(|number| put(folder.join(format!("notes/{number}.txt")), &dice.code(&words, 200_000)));
        }
        "small" => (0..4000).for_each(|number| {
            let size = 100 + dice.below(6000);
            put(folder.join(format!("{}/{number}.json", number % 40)), &dice.code(&words, size));
        }),
        // A piece that can be compressed well, one that cannot be compressed at all, and one in between.
        "large" => {
            let mut out = BufWriter::new(File::create(folder.join("image.dat")).unwrap());
            for part in 0..256 {
                match part % 4 {
                    0 => out.write_all(&dice.noise(1 << 20)).unwrap(),
                    1 => out.write_all(&vec![part as u8; 1 << 20]).unwrap(),
                    _ => out.write_all(&dice.code(&words, 1 << 20)[..1 << 20]).unwrap(),
                }
            }
            out.flush().unwrap();
        }
        // A single large video file that is already compressed.
        "video" => {
            let mut out = BufWriter::new(File::create(folder.join("clip.mp4")).unwrap());
            for _ in 0..2048 {
                out.write_all(&dice.noise(1 << 20)).unwrap();
            }
            out.flush().unwrap();
        }
        other => panic!("there is no case called {other}"),
    }
}

fn files_in(path: &Path) -> Vec<PathBuf> {
    let (mut files, mut stack) = (Vec::new(), vec![path.to_path_buf()]);
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if path.is_file() {
            files.push(path);
        }
    }
    files
}

fn size_of(files: &[PathBuf]) -> u64 {
    files.iter().map(|file| file.metadata().unwrap().len()).sum()
}

fn level_of(name: &str) -> Level {
    match name {
        "auto" => Level::Auto,
        "store" => Level::Store,
        "fast" => Level::Fast,
        "normal" => Level::Normal,
        "high" => Level::High,
        "best" => Level::Best,
        other => panic!("there is no level called {other}"),
    }
}

/// It comes last if there is one.
fn password(rest: &[&str]) -> Option<String> {
    rest.first().map(|password| password.to_string())
}

fn open(path: &str, rest: &[&str]) -> Archive {
    let archive = Archive::open(path.as_ref(), &OpenOptions { password: password(rest), ..Default::default() }).unwrap();
    assert_eq!(archive.info.encrypted, !rest.is_empty());
    archive
}

fn main() {
    if let Some(path) = std::env::var("DZ_CODEC_PATH").ok().filter(|p| !p.is_empty()) {
        dz_engine::codec::use_codec(Path::new(&path)).unwrap();
        assert!(dz_engine::codec::is_loaded());
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let begun = Instant::now();
    // What came out, and whether it has to be on the disk before this ends.
    let (output, settles) = match words.as_slice() {
        ["make", case, folder] => {
            make(case, folder.as_ref());
            (PathBuf::from(folder), true)
        }
        ["compress", kind, level, from, to, rest @ ..] => {
            let kind = if *kind == "zip" { Kind::Zip } else { Kind::SevenZip };
            let options = CreateOptions { level: level_of(level), password: password(rest), ..CreateOptions::new(to.into(), kind) };
            let created = create(&[from.into()], &options, &Arc::default()).unwrap();
            assert!(created.failures.is_empty() && !created.left_out);
            (created.output, false)
        }
        ["extract", from, to, rest @ ..] => {
            let archive = open(from, rest);
            let options = ExtractOptions { layout: Layout::Flat, ..ExtractOptions::smart(to.as_ref()) };
            assert!(extract(&archive, &options, &Arc::default()).unwrap().is_complete());
            (PathBuf::from(to), false)
        }
        ["test", from, rest @ ..] => {
            assert!(test(&open(from, rest), &Arc::default()).unwrap().is_empty());
            (PathBuf::from(from), false)
        }
        ["settle", path] => (PathBuf::from(path), true),
        other => panic!("{other:?}"),
    };
    let (seconds, written) = (begun.elapsed().as_secs_f64(), written());
    let files = files_in(&output);
    if settles {
        // Windows would write it some time later, when nobody is looking any more.
        files.iter().for_each(|file| drop(FileOptions::new().write(true).open(file).and_then(|file| file.sync_all())));
    }
    println!("{{\"seconds\":{seconds},\"written\":{written},\"files\":{},\"bytes\":{},\"codec\":{}}}", files.len(), size_of(&files), dz_engine::codec::is_loaded());
}
'@

New-Item -ItemType Directory -Force "$project\src" | Out-Null
[IO.File]::WriteAllText("$project\Cargo.toml", $manifest)
[IO.File]::WriteAllText("$project\src\main.rs", $source)
# The same versions of everything that the engine is built from.
Copy-Item "$repo\Cargo.lock" "$project\Cargo.lock"
$before = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = "$project\target"
try {
    $said = cargo build --release --quiet --manifest-path "$project\Cargo.toml" 2>&1
    if ($LASTEXITCODE) { $said | ForEach-Object { "$_" }; throw "The program for measuring could not be built ($LASTEXITCODE)." }
} finally { $env:CARGO_TARGET_DIR = $before }
$tool = "$project\target\release\dz-bench.exe"

function Invoke-Tool([string[]]$Arguments) {
    $said = & $tool @Arguments
    if ($LASTEXITCODE) { throw "dz-bench $Arguments failed ($LASTEXITCODE)." }
    $said | ConvertFrom-Json
}

# Everything that was ever written to the disk with the data since Windows has started, or nothing if nobody counts.
$drive = [IO.Path]::GetPathRoot($data).TrimEnd('\')
function Get-Written {
    $disk = Get-CimInstance Win32_PerfRawData_PerfDisk_PhysicalDisk -ErrorAction Ignore | Where-Object { $_.Name -split ' ' -contains $drive } | Select-Object -First 1
    if ($disk) { [double]$disk.DiskWriteBytesPersec }
}

function Get-Median([double[]]$Values) {
    $sorted = @($Values | Sort-Object)
    $middle = [Math]::Floor($sorted.Count / 2)
    if ($sorted.Count % 2) { $sorted[$middle] } else { ($sorted[$middle - 1] + $sorted[$middle]) / 2 }
}

# Does it as often as wanted. `Output` is what there is to see on the disk afterwards.
function Measure-Step([string[]]$Arguments, [string]$Output) {
    $times = @()
    $first = $null
    foreach ($round in 1..$Rounds) {
        if ($Output -and (Test-Path -LiteralPath $Output)) { Remove-Item -LiteralPath $Output -Recurse -Force }
        $start = if ($round -eq 1) { Get-Written }
        $result = Invoke-Tool $Arguments
        $times += $result.seconds
        if ($round -eq 1) {
            if ($Output) { $result = Invoke-Tool 'settle', $Output | Select-Object files, bytes, @{ n = 'written'; e = { $result.written } } }
            $end = Get-Written
            $first = @{ Files = $result.files; Bytes = $result.bytes; Logical = $result.written; Physical = if ($null -ne $start -and $null -ne $end) { $end - $start } }
        }
    }
    $first.Seconds = Get-Median $times
    $first
}

$rows = @()
$secret = @($Password | Where-Object { $_ })
if (Test-Path -LiteralPath $data) { Remove-Item -LiteralPath $data -Recurse -Force }
New-Item -ItemType Directory $data | Out-Null
try {
    $number = 0
    foreach ($case in $Cases) {
        foreach ($kind in $Kinds) {
            Write-Progress 'dz-bench' "$case, $kind" -PercentComplete (100 * $number++ / ($Cases.Count * $Kinds.Count))
            $from, $archive, $to = "$data\$case", "$data\$case.$kind", "$data\out"
            if (-not (Test-Path -LiteralPath $from)) { $made = Invoke-Tool 'make', $case, $from }
            $compress = Measure-Step (@('compress', $kind, $Level, $from, $archive) + $secret) $archive
            $extract = Measure-Step (@('extract', $archive, $to) + $secret) $to
            $test = Measure-Step (@('test', $archive) + $secret) ''
            if ($extract.Files -ne $made.files -or $extract.Bytes -ne $made.bytes) { throw "${case}.${kind}: $($extract.Files) files came out of it, and $($made.files) went in." }
            $rows += [pscustomobject]@{
                Case = $case; Kind = $kind; Level = $Level; Encrypted = [bool]$secret; Files = $made.files; SourceBytes = $made.bytes; ArchiveBytes = $compress.Bytes
                CompressSeconds = $compress.Seconds; ExtractSeconds = $extract.Seconds; TestSeconds = $test.Seconds
                CompressLogical = $compress.Logical; CompressPhysical = $compress.Physical; ExtractLogical = $extract.Logical; ExtractPhysical = $extract.Physical
            }
            Remove-Item -LiteralPath $archive, $to -Recurse -Force
        }
        Remove-Item -LiteralPath $from -Recurse -Force
    }
} finally {
    Write-Progress 'dz-bench' -Completed
    # Virus scanners may still be looking at some of it.
    foreach ($wait in 0, 500, 2000) {
        Start-Sleep -Milliseconds $wait
        Remove-Item -LiteralPath $data -Recurse -Force -ErrorAction Ignore
        if (-not (Test-Path -LiteralPath $data)) { break }
    }
    if (Test-Path -LiteralPath $data) { Write-Warning "$data could not be deleted." }
}

$mb = { param($bytes) if ($null -eq $bytes) { '-' } else { '{0:n1}' -f ($bytes / 1MB) } }
$rows | Format-Table -AutoSize @(
    'Case', 'Kind'
    @{ n = 'Files'; e = { '{0:n0}' -f $_.Files }; a = 'right' }
    @{ n = 'MB'; e = { & $mb $_.SourceBytes }; a = 'right' }
    @{ n = 'Packed MB'; e = { & $mb $_.ArchiveBytes }; a = 'right' }
    @{ n = '%'; e = { '{0:n1}' -f (100 * $_.ArchiveBytes / $_.SourceBytes) }; a = 'right' }
    @{ n = 'Compress s'; e = { '{0:n2}' -f $_.CompressSeconds }; a = 'right' }
    @{ n = 'Extract s'; e = { '{0:n2}' -f $_.ExtractSeconds }; a = 'right' }
    @{ n = 'Test s'; e = { '{0:n2}' -f $_.TestSeconds }; a = 'right' }
    @{ n = 'C logical'; e = { & $mb $_.CompressLogical }; a = 'right' }
    @{ n = 'C physical'; e = { & $mb $_.CompressPhysical }; a = 'right' }
    @{ n = 'X logical'; e = { & $mb $_.ExtractLogical }; a = 'right' }
    @{ n = 'X physical'; e = { & $mb $_.ExtractPhysical }; a = 'right' }
) | Out-String -Width 200
"level $Level$($secret ? ', encrypted' : ''), median of $Rounds, MB written while compressing (C) and extracting (X)"
if ($Csv) { $rows | Export-Csv $Csv; "written to $Csv" }
