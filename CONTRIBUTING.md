# 개발 안내

## 빌드와 테스트

Windows 11(64비트), Rust(MSVC 툴체인), PowerShell 7이 필요합니다.

```powershell
.\scripts\check.ps1 -Tests all                 # 빌드하고 모든 테스트를 돌림
.\scripts\check.ps1 -Tests app -Filter 이름    # 이름에 맞는 앱 테스트만
.\scripts\check.ps1 -Tests none comic:dark     # 화면을 그림으로 저장(target\shots)
.\scripts\release.ps1                          # dist\DobongZip.exe
```

- 동영상 테스트의 일부는 FFmpeg로 견본을 만듭니다. 없으면 그 부분은 건너뛰고 통과합니다. `-Films`를 주면 건너뛰지 않고 실패합니다.
- `setup::tests::the_copy_that_sweeps_takes_itself_away`는 제 exe를 임시 폴더에 복사해 실행하고 지웁니다. 백신이 막으면 `-Skip the_copy_that_sweeps_takes_itself_away`로 뺍니다.
- 디버그 빌드는 설정을 `HKCU\Software\DobongZip-Trial`에, 배포 빌드는 `HKCU\Software\DobongZip`에 둡니다.
- 실제 창은 `scripts\dev\hidden.ps1`로 보이지 않는 데스크톱에서 시험합니다. 쓰는 방법은 `scripts\dev`의 각 파일 맨 위에 있습니다.

## 구조

- `crates\engine`: 내장한 `7z.dll`을 COM으로 부릅니다. 풀기, 만들기, 파일 이름 인코딩, 휴지통을 맡습니다. ZIP은 스스로도 만들고(`zipwrite.rs`, 암호는 `zipcrypt.rs`) 읽습니다(`spans.rs`).
  - Windows에 무엇을 묻는 코드는 `platform`에만 둡니다. 7-Zip과 이어지는 `sevenzip.rs`만 예외입니다. 다른 곳에서 쓰면 `check.ps1`이 부르는 `boundary.ps1`이 실패합니다.
- `crates\common`: 엔진과 앱이 함께 쓰는 번역과 작은 함수입니다. 표준 라이브러리만 씁니다. 엔진이 같은 이름으로 다시 내보냅니다.
- `crates\codec`: ZIP을 더 빠르게 압축하고 푸는 `dz-codec.dll`입니다. zlib-rs를 씁니다. 작업 공간(workspace)에 들어 있지 않아 `check.ps1 -Tests all`과 `release.ps1`이 따로 빌드합니다. exe는 함께 빌드한 것과 SHA-256이 같은 코덱만 씁니다.
- `crates\app`: Direct2D로 직접 그리는 UI입니다.
  - 바탕: `window.rs`, `gfx.rs`, `ui.rs`
  - 창과 목록: `app.rs`, `shelf.rs`
  - 사진과 만화책: `viewer.rs`, `comic.rs`, `pairs.rs`, `flip.rs`, `loader.rs`, `decode.rs`
  - 전자책: `epub.rs`, `markup.rs`, `styles.rs`가 읽고, `typeset.rs`, `pages.rs`, `printer.rs`가 조판하고, `reader.rs`가 보여 줍니다. TXT는 `novel.rs`, PDF는 `pdf.rs`입니다.
  - 동영상: `player.rs`(화면), `playback.rs`(재생 방법 고르기), `media.rs`(Media Foundation), `ffmpeg.rs`, `subtitle.rs`
  - 사진과 동영상의 정보(Tab): `facts.rs`가 모으고 `factsview.rs`가 보여 줍니다. 사진은 `imageinfo.rs`, `exif.rs`, `recipe.rs`(AI로 만든 그림의 설정)가, 동영상은 `filminfo.rs`가 읽습니다.
  - 작업, 설정, 설치: `job.rs`, `config.rs`, `settings.rs`, `setup.rs`, `update.rs`

## 지킬 것

- **문구**는 한국어와 영어를 나란히 적습니다: `tr("한국어", "English")`. 영어가 빠지면 `crates\engine\tests\lang.rs`가 실패합니다.
- **원본을 지우는 코드**는 경로만 보고 지우지 않습니다. 처음 읽은 그 파일인지 `identity.rs`로 다시 확인합니다.
- **무엇을 열었는지 적는 코드**는 `Config::is_secret()`을 먼저 봅니다.
- **고르는 옵션**은 순서가 레지스트리에 저장되므로 새 항목은 목록 끝에 더합니다. 파일 아이콘의 순서도 같습니다.
- **테스트**에서 `Config::update`나 `save`를 부르지 않습니다. 개발하는 사람의 설정이 바뀝니다.
- **외부 크레이트**는 되도록 더하지 않습니다.
- **외부 프로그램**은 7-Zip(`7z.dll`)만 exe에 넣습니다. `dz-codec.dll`, FFmpeg, Pretendard처럼 다른 것은 따로 두고, 없어도 동작하게 합니다.
- **exe의 크기**보다 성능이 먼저입니다. 그렇다고 까닭 없이 늘리지는 않습니다.

## 새 버전 내기

업데이트는 서명된 `latest.txt`를 GitHub Releases에서 읽습니다. 서명 키는 만든 사람만 가지고 있습니다.

1. `Cargo.toml`의 버전을 올리고, `cargo build`로 `Cargo.lock`도 맞춘 뒤 함께 커밋해서 푸시합니다.
2. `.\scripts\publish.ps1 -Full -Notes '달라진 점', '또 하나'`를 실행합니다. 테스트, 빌드, 서명을 하고 `dist\release`에 올릴 파일을 만듭니다. `-Full`을 빼면, `dist`에 같은 버전의 Full 패키지가 이미 있을 때만 그것도 새로 만들어 냅니다. [GitHub CLI](https://cli.github.com)가 있으면 릴리스까지 만들고, GitHub가 새 버전을 최신으로 알려 줄 때까지 5초씩 쉬며 서른여섯 번까지 물어본 뒤 확인합니다. 쉬는 시간만 3분쯤이고, 답이 늦으면 더 걸립니다.
3. GitHub CLI가 없으면 안내에 나온 주소에서 거기 적힌 파일을 모두 직접 올린 뒤 `.\scripts\publish.ps1 -Check`로 확인합니다. `dz-codec.dll`이 빠지면 Lite를 Full로 바꿀 수 없습니다.

`publish.ps1`은 빌드하기 전에 `.\scripts\updates.ps1`로 외부 소스(`7z.dll`의 7-Zip, `dz-codec.dll`의 zlib-rs, FFmpeg, Pretendard, 나머지 크레이트)에 새 버전이 있는지 봅니다. 새 버전이 있거나 확인하지 못한 것이 있으면 멈춥니다. 그대로 내려면 `-KeepOld`를 줍니다. `updates.ps1`은 보기만 하고 아무것도 고치지 않으며, 따로 돌려도 됩니다. DLL이나 Full 패키지에 넣는 파일을 더하면 `updates.ps1`의 `$shipped`에도 적습니다. 빠뜨리면 멈춥니다.

다음 때에도 멈추고, 이때는 그대로 내는 옵션이 없습니다.

- **`Cargo.lock`이 `Cargo.toml`과 맞지 않을 때**: 그대로 두면 빌드하면서 바뀌어, 커밋한 소스와 배포한 exe가 달라집니다.
- **exe가 `release.ps1`의 `$most`보다 클 때**: 글꼴처럼 큰 것이 잘못 들어갔는지 봅니다. 그만한 까닭이 있어 커진 것이면 그 숫자를 올려 커밋합니다.

`dz-codec.dll`이 배포된 버전의 것과 달라져도 멈춥니다. Full을 쓰는 사람이 모두 업데이트한 뒤에 코덱을 다시 받아야 하기 때문입니다. `crates\codec`이나 zlib-rs를 고쳤을 때는 물론이고, Rust 버전만 올려도 코덱이 달라질 수 있습니다. 일부러 바꿨으면 `-NewCodec`을 줍니다.

고쳐서 따로 배포하려면 `update.rs`의 `RELEASES`와 `AUTHOR`를 자신의 것으로 바꿔야 합니다. 그대로 두면 원래 프로그램으로 업데이트됩니다.
