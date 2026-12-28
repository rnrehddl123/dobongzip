# Prints every place where the engine asks Windows for something other than through its module `platform` or the binding to 7-Zip
# (sevenzip.rs). Nothing at all may do so in `common`. No output means that everything is fine. check.ps1 fails otherwise.
# Modules called `tests` at the end of a file do not count. A callback for 7-Zip takes what it needs from sevenzip.rs.
# Before that, it looks through a few samples, and says so if it is wrong about one of them.
$engine = (Resolve-Path -LiteralPath "$PSScriptRoot\..\crates\engine\src").ProviderPath
$common = (Resolve-Path -LiteralPath "$PSScriptRoot\..\crates\common\src").ProviderPath

# Comments, which may be inside of each other, then texts and single characters. A lifetime such as 'a is none of them.
$unread = [regex]::new(@'
//[^\n]*
| /\*(?>[^/*]+|(?<deep>/\*)|(?<-deep>\*/)|/(?!\*)|\*(?!/))*(?(deep)(?!))\*/
| \b[bc]?r(?<hashes>\#*)"[\s\S]*?"\k<hashes>
| (?:\b[bc])?"(?:[^"\\]|\\[\s\S])*"
| (?:\bb)?'(?:\\[^\n][^'\n]*|[\uD800-\uDBFF][\uDC00-\uDFFF]|[^'\\\n\uD800-\uDFFF])'
'@, 'IgnorePatternWhitespace, ExplicitCapture, Compiled')

# A statement can go over several lines, and everything in it counts, such as `use std::{io, os::windows::fs}` and `use windows as other`.
# Something of our own may be called `windows_...`, but not what a path begins with. Also functions of libraries that somebody declares.
$outside = [regex]::new(@'
\buse\s[^;]*?(?<![\w.])(?<at>windows)\b
| \buse\s*(::\s*)?(\{[^;]*?(?<![\w.]))?(r\#)?(?<at>windows_\w+)\b
| \bextern\s+crate\s+(r\#)?(?<at>windows(_\w+)?)\b
| (?<![\w.])(?<at>windows(_\w+)?)\s*::
| \b(?<at>extern)\s+"system"
| (?<at>\#)\s*!?\s*\[\s*link\b
'@, 'IgnorePatternWhitespace, ExplicitCapture, Compiled')

# The same code without what nobody runs. Every line and every column stays where it is.
function Hide-Unread([string]$code) {
    $unread.Replace($code, [Text.RegularExpressions.MatchEvaluator] {
        param($found)
        # This one says how a function is called.
        if ($found.Value -cmatch '^[^"]*"system"#*$') { return '"system"'.PadLeft($found.Length) }
        $found.Value -replace '[^\r\n]', ' '
    })
}

# The numbers of the lines that ask Windows for something, and 0 if the end of the tests is not to be seen.
function Find-Crossing([string]$code) {
    $lines = (Hide-Unread $code).Split("`n").TrimEnd()
    $isTest = $false
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($isTest) {
            if ($lines[$i] -ceq '}') { $isTest = $false }
            $lines[$i] = ''
        } elseif ($i -and $lines[$i] -cmatch '^(pub\(crate\) )?mod tests \{$' -and $lines[$i - 1] -ceq '#[cfg(test)]') {
            $isTest = $true
        }
    }
    $rest = $lines -join "`n"
    $outside.Matches($rest) | ForEach-Object { $rest.Substring(0, $_.Groups['at'].Index).Split("`n").Count } | Sort-Object -Unique
    # Otherwise nobody would look at anything behind them.
    if ($isTest) { 0 }
}

$samples = @(
    # Ways to ask Windows, with the line in which that happens.
    @('use std::os::windows::fs::FileExt;', 1),
    @("use std::os::`n windows::fs::FileExt;", 2),
    @("use std::os::windows`n    ::fs::FileExt;", 1),
    @("use std::{`n    io,`n    os::{`n        windows as other,`n    },`n};", 4),
    @("use`n    windows`n    as other;", 2),
    @("pub(crate) use std::os::/* here */`r`n    windows;", 2),
    @("use`n    ::windows_sys as sys;", 2),
    @("use {std::io,`n    windows_core as core};", 2),
    @("extern crate`n    windows_sys as sys;", 2),
    @('let a = windows_core :: w!("a");', 1),
    @("windows_core::link!(`"a.dll`" `"system`" fn A());", 1),
    @("unsafe extern`n    `"system`" {}", 1),
    @('extern r#"system"# fn a() {}', 1),
    @("#[`n    link(name = `"a`")]", 1),
    # What only looks like the beginning of a text or a comment hides nothing.
    @("let a = '`"'; windows::a(); let b = '`"';", 1),
    @("let a = `"//`"; windows::a();", 1),
    @("fn a<'a>(b: &'a str) { windows::a() } // 'a", 1),
    @("let a = `"\\`"; windows::a(); let b = `"\`"`";", 1),
    @("/* /* */ */ windows::a();", 1),
    @("#[cfg(test)]`nmod tests {`n    let a = r`"`n}`n`";`n    windows::a();`n}`nwindows::b();", 8),
    # The tests do not come to an end.
    @("#[cfg(test)]`nmod tests {`n    a();`n    }", 0),
    # Nothing of this asks anybody.
    @("// use std::os::windows::fs;`n/* windows::a()`n/* use windows; */ windows::b() */"),
    @("let a = `"use std::os::windows::fs; `\`" windows::a() extern \`"system\`"`";"),
    @("let a = r#`"`" windows::a() `"#; let b = b`"windows::b`"; let c = `"`n use windows;`";"),
    @("let a = `"system`"; let b = data.windows(4); use_it(a); b::<'a'>();"),
    @('pub use crate::platform::text::{windows_is_korean, other};'),
    @("use std::io;`nlet found = data`n    .windows(4)`n    .count();"),
    @("#[cfg(windows)]`nfn a() { let windows = 1; }`n#[cfg(test)]`nmod tests {`n    use std::os::windows::fs;`n}")
)
foreach ($sample in $samples) {
    $code, $expected = $sample
    $found = @(Find-Crossing $code)
    if ("$found" -cne "$expected") { "scripts\boundary.ps1: found '$found' instead of '$expected' in the sample: $code" }
}

$files = Get-ChildItem -LiteralPath $engine, $common -Recurse -Filter *.rs -ErrorAction Stop | Where-Object {
    $_.FullName -ne "$engine\sevenzip.rs" -and -not $_.FullName.StartsWith("$engine\platform\")
}
foreach ($file in $files) {
    $code = [IO.File]::ReadAllText($file.FullName)
    $name = [IO.Path]::GetRelativePath("$PSScriptRoot\..", $file.FullName)
    foreach ($number in Find-Crossing $code) {
        if ($number) { "{0}:{1}: {2}" -f $name, $number, $code.Split("`n")[$number - 1].Trim() }
        else { "{0}: the last line of the tests has to be nothing but a brace" -f $name }
    }
}
