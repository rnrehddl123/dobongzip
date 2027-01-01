# 도봉집 (DobongZip)

압축파일을 풀고, 안에 든 사진·만화·동영상·음악을 풀지 않고 바로 보고 듣고, 전자책과 PDF도 읽는 Windows 프로그램입니다. 사진을 자르거나, 사진·동영상·음악을 다른 형식으로 바꿀 수도 있습니다. Rust로 만들었고 exe 하나로도 동작합니다.

*DobongZip is an archiver for Windows 11 that also opens the pictures, comics, videos and music inside archives without unpacking them, and reads EPUB, TXT and PDF files. It can also crop pictures and convert pictures, videos and music. It is written in Rust, runs from a single exe or from a USB stick, and speaks Korean and English.*

**[내려받기](https://github.com/rnrehddl123/dobongzip/releases/latest)**: 보통은 파일 하나인 **Lite**로 충분합니다. ZIP을 [더 빠르게](#속도) 다루고 싶으면 **Full**을 받으세요.

<p align="center">
  <img src="docs/images/home.png" width="800" alt="첫 화면">
</p>

## 기능

### 압축과 찾기

- **압축**: ZIP, 7z, RAR, TAR 등을 풉니다. 제대로 다 풀렸을 때만 원본을 지우는 "풀고 삭제"가 있습니다. 새로 만들 수 있는 것은 ZIP과 7z이며, 만들 때 여러 파일로 나누거나 AES-256으로 암호를 걸 수 있습니다. ZIP과 7z은 안에 든 파일과 폴더의 이름도 다시 압축하지 않고 바꿉니다(`F2`). 옛날 ZIP의 파일 이름이 깨져 보이면 코드페이지를 한국어·일본어·중국어 등으로 바꿔 바로잡습니다.
- **찾기와 고르기**: 폴더 안의 압축파일들을 풀지 않고, 그 안에 든 파일을 이름으로 한꺼번에 찾습니다(`Ctrl+Shift+F`). 찾은 것을 누르면 그 압축파일이 열리고 그 파일로 갑니다. `.tar.gz`처럼 풀어야 목록이 나오는 것, 목록까지 암호를 건 것, 클라우드에만 있는 것은 건너뛰고 까닭과 개수를 알려 줍니다. 빈 곳에서 마우스를 끌면 상자에 닿은 파일을 한꺼번에 고릅니다.

<p align="center">
  <img src="docs/images/search.png" width="640" alt="폴더 안의 압축파일들을 풀지 않고 한꺼번에 찾기">
</p>

### 사진, 만화, 전자책

- **사진과 만화책**: 압축파일 안의 사진을 바로 봅니다. 두 쪽 보기, 책장 넘기기, 이어 읽기, 바랜 스캔본을 또렷하게 보기를 지원합니다. SVG·SVGZ를 직접 그리고, HEIC·AVIF·PSD·TGA·EXR·HDR·QOI·JP2처럼 Windows가 못 여는 사진은 FFmpeg로 보여 줍니다. 웹 브라우저에서 사진을 창에 끌어다 놓으면 저장하지 않고도 봅니다.
- **전자책과 PDF**: EPUB과 TXT를 직접 조판해 보여 줍니다. 목차, 책갈피, 찾기, 루비를 지원합니다. PDF는 쪽을 넘겨 보는 것만 됩니다.

<p align="center">
  <img src="docs/images/comic.png" width="49%" alt="만화책 두 쪽 보기와 책장 넘기기">
  <img src="docs/images/book.png" width="49%" alt="전자책 조판 화면">
</p>

- **자르기와 찜하기**: 사진을 보다가 `C` 키를 누르면 비율(자유·원본·1:1·4:3·16:9·3:2)을 맞추고 90° 회전하거나 좌우·상하로 뒤집어 원하는 부분만 잘라 새 파일(JPG·PNG·WebP·AVIF)로 저장하거나 클립보드에 복사합니다. 마음에 드는 사진은 `L` 키로 정해 둔 폴더에 복사합니다.
- **EXIF와 AI 그림 정보**: 사진이나 동영상을 보다가 `Tab` 키를 누르면 카메라 촬영 정보(EXIF)와 동영상 코덱·비트레이트를 보여 줍니다. Stable Diffusion(WebUI·Forge), ComfyUI, NovelAI(스텔스 PNG 포함)로 만든 AI 그림의 프롬프트·모델·LoRA·시드 같은 생성 정보도 압축파일을 풀지 않고 확인하고, 항목별이나 한꺼번에 복사합니다.

<p align="center">
  <img src="docs/images/crop.png" width="49%" alt="사진 자르기">
  <img src="docs/images/facts.png" width="49%" alt="EXIF와 AI 그림 정보">
</p>

### 동영상과 음악

- **동영상**: 압축파일 안의 동영상을 자막(SRT, VTT, SMI, ASS)과 함께 재생합니다. 자막은 글자 테두리로 나오고, 설정이나 자막 메뉴에서 어두운 배경 상자를 켤 수도 있습니다. 다음에 열면 보던 곳부터 이어지고, 오디오 트랙이 여럿이면 골라 듣습니다(`A`). MP4에 챕터가 있으면 시간 막대에 표시하고, `Ctrl+PageUp`/`PageDown`으로 앞뒤 챕터를 오갑니다. `Ctrl+G`로 원하는 시각으로 바로 가거나 `Ctrl+←`/`→`로 한 프레임씩 움직입니다. 보던 화면은 자막과 함께 `Ctrl+C`로 복사하거나 `Ctrl+S`로 저장하고, `L` 키로 정해 둔 폴더에 모읍니다.

<p align="center">
  <img src="docs/images/video.png" width="640" alt="동영상과 자막 재생">
</p>

- **음악**: 압축파일이나 폴더 안의 음악(MP3, FLAC, M4A, AAC, WAV, WMA, OGG, OPUS 등)을 작은 미니 플레이어로 바로 듣습니다. Windows가 재생하지 못하는 형식이나 변환에는 FFmpeg를 쓰며, 없으면 받을지 물어봅니다. 사진·만화·전자책·동영상·음악 창은 모두 `Ctrl+T`로 화면 맨 위에 고정할 수 있습니다.

<p align="center">
  <img src="docs/images/music.png" width="420" alt="음악 미니 플레이어">
</p>

### 변환과 구간 저장

원본은 그대로 두고 새 파일로 저장합니다.

- **사진**: 폴더나 압축파일에서 여러 장을 고르거나 뷰어에서 보는 사진(웹에서 끌어다 놓은 사진 포함)을 풀지 않고 바로 JPG·PNG·WebP·AVIF로 바꿉니다. 품질·크기·최대 용량(JPG·WebP·AVIF)도 정할 수 있습니다. 움직이는 GIF는 MP4·WebP로 바꿉니다.
- **동영상과 음악**: 폴더의 동영상과 음악은 물론, 압축파일 안의 것도 풀지 않고 바로 MP4(H.264·HEVC)·MP3·M4A·Opus·FLAC·WAV나 60초 이하 움짤(GIF·WebP)로 바꾸고, 동영상에서 소리만 꺼낼 수도 있습니다. 그래픽카드(GPU)가 지원하면 MP4를 더 빠르게 만들고, 폴더의 동영상 여러 개를 하나로 이어 붙일 수도 있습니다. 재생하면서 `[` `]` 키로 구간을 잡아 필요한 부분만 잘라 저장하며, 화질 그대로 빠르게 자르기도 지원합니다. 압축파일 안의 파일을 바꾸면 새 파일은 압축파일이 있는 폴더에 저장하고, 압축파일은 그대로 둡니다. 변환 창에서 전문가용을 켜면 코덱·해상도·프레임·음질·최대 용량 같은 세부 옵션도 고릅니다.

<p align="center">
  <img src="docs/images/encode.png" width="45%" alt="동영상 변환과 구간 저장 창">
  <img src="docs/images/convert.png" width="53%" alt="사진 변환 창">
</p>

### 그 밖에

- **명령줄 프로그램(`dz.exe`)**: 도봉집의 압축 엔진과 고속 ZIP 코덱을 파일 하나로 묶은 콘솔 프로그램입니다. 스크립트와 AI 에이전트가 쓰기 좋게 아무것도 묻지 않고, `--json`/`--ndjson` 구조화 출력과 의미 있는 종료 코드를 제공합니다. 압축파일을 풀지 않고 안의 파일을 바로 읽거나(`read`), 여러 압축파일을 한꺼번에 찾고(`search`), 쓰기 전에 결과를 미리 확인(`--dry-run`)할 수 있습니다(`dz schema`로 전체 명세 출력).
- **탐색기 메뉴**: 파일을 오른쪽 클릭하면 "도봉집" 메뉴 하나에 풀기, "다른 곳에 풀기…", 압축하기가 모여 있습니다.
- **기록 남기지 않기**: 설정에서 '기록 남기지 않기'를 켜면 최근에 연 것과 보던 곳을 적지 않습니다. 한 번만 필요하면 '기록 없이 새 창에서 열기'를 씁니다.
- **자동 업데이트**: 만든 사람의 키로 서명된 새 버전만 설치합니다. 설치하지 않고 실행한 경우에도 새 버전이 나오면 알려 줍니다.
- **두 가지 디자인**: 익숙한 압축 프로그램처럼 쓰고 싶으면 설정의 **일반 > 디자인**에서 "고전"을 고릅니다. 도구 모음이 있고, 목록이 촘촘하고 자세하며(열 너비 조절·숨기기, 가로 스크롤, `Alt+Enter` 압축파일 정보 창), 움직이는 효과가 없습니다.

<p align="center">
  <img src="docs/images/classic.png" width="640" alt="고전 디자인으로 연 압축파일">
</p>

<details>
<summary>자주 쓰는 단축키</summary>

| 화면 | 키 |
| --- | --- |
| 목록 | `Ctrl+F` 찾기 · `Ctrl+Shift+F` 폴더의 압축파일 안까지 찾기 · `F2` 이름 바꾸기 · `Alt+Enter` 압축파일 정보 |
| 사진·만화 | `C` 자르기 · `L` 찜하기 · `B` 만화책처럼 보기 · `Tab` 정보 · `Ctrl+←`/`→` 이전·다음 권 |
| 동영상·음악 | `←`/`→` 5초 · `Shift+←`/`→` 30초 · `Ctrl+←`/`→` 한 프레임(음악 0.1초) · `Ctrl+G` 시간 이동 · `Ctrl+PageUp`/`PageDown` 앞뒤 챕터 · `[` `]` 구간 · `C` 자막 켜기·끄기 · `A` 오디오 트랙 · `Ctrl+C` 현재 화면 복사 · `Ctrl+S` 현재 화면 저장 · `L` 현재 화면 찜하기 · `Tab` 정보 |
| 전자책 | `T` 목차 · `B` 책갈피 · `Ctrl+F` 찾기 |
| 보기 공통 | `F` 전체 화면 · `Ctrl+T` 항상 위 · `Esc` 돌아가기(목록 없이 열었으면 닫기) |

</details>

## 속도

공개 시험 자료인 Silesia(파일 12개, 211.9MB)를 '보통' 단계로 압축하고 푼 시간입니다. **만든 사람의 개인 컴퓨터 한 대에서 잰 값이라, 컴퓨터와 파일에 따라 달라집니다.** 크기는 원본을 100%로 본 것입니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bench-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/images/bench-light.svg">
  <img src="docs/images/bench-light.svg" width="880" alt="도봉집 2.0.0 Full과 Lite, B, N, 7-Zip 26.07의 ZIP 압축, ZIP 풀기, 7z 압축 시간과 압축한 크기를 견준 막대그래프. 정확한 수치는 아래 표에 있습니다.">
</picture>

<details>
<summary>정확한 수치 표로 보기</summary>

| 프로그램 | ZIP 압축 | ZIP 크기 | ZIP 풀기 | 7z 압축 | 7z 크기 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 도봉집 Full | 0.19초 | 68.9MB (32.5%) | 0.10초 | 15.6초 | 49.6MB (23.4%) |
| 도봉집 Lite | 0.94초 | 65.9MB (31.1%) | 0.20초 | 15.6초 | 49.6MB (23.4%) |
| B | 0.20초 | 69.2MB (32.7%) | 0.19초 | 11.7초 | 49.8MB (23.5%) |
| N | 3.78초 | 65.6MB (31.0%) | 0.74초 | 15.6초 | 49.6MB (23.4%) |
| 7-Zip 26.07 | 3.65초 | 65.6MB (31.0%) | 0.76초 | 15.5초 | 49.6MB (23.4%) |

</details>

B(상용)와 N(오픈소스)은 다른 두 압축 프로그램입니다. 7z 압축은 B가 더 빠릅니다. 도봉집의 기본 단계인 '알아서'로 ZIP을 만들면 Full은 0.18초, Lite는 0.26초 걸립니다.

- 2026년 12월 31일에 도봉집 2.0.0을 Windows 11(i7-13700KF, 32GB, SATA SSD, 백신 켜짐)에서 여러 번 잰 가운데 값입니다.
- 모든 프로그램을 창 없이 명령줄(CLI)로 쟀습니다. 도봉집은 배포하는 명령줄 프로그램이 없어서, 앱과 같은 압축 엔진을 시험용 명령줄 도구로 쟀습니다. 창을 여는 시간은 어느 쪽에도 들어 있지 않습니다.
- 도봉집은 잴 때마다 0.04초까지 더 걸릴 수 있습니다. Full과 B의 ZIP 압축처럼 그 안의 차이는 비슷한 것으로 봅니다.

### 저사양 PC에서

2코어 Intel N100에 메모리 4GB, 그래픽카드가 없는 Windows 10 가상 PC에서 같은 방법으로 잰 시간과 압축한 크기입니다(2026년 12월 31일, 도봉집 2.0.0). ZIP은 위와 같은 Silesia로, 7z는 로그 파일 67.1MB로 쟀습니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bench-lowspec-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/images/bench-lowspec-light.svg">
  <img src="docs/images/bench-lowspec-light.svg" width="880" alt="저사양 PC에서 도봉집 2.0.0 Full과 Lite, B, N, 7-Zip의 ZIP 압축, ZIP 풀기, 7z 압축 시간과 압축한 크기를 견준 막대그래프. 정확한 수치는 아래 표에 있습니다.">
</picture>

<details>
<summary>정확한 수치 표로 보기</summary>

| 프로그램 | ZIP 압축 | ZIP 크기 | ZIP 풀기 | 7z 압축 | 7z 크기 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 도봉집 Full | 2.31초 | 68.9MB (32.5%) | 1.40초 | 40.0초 | 11.6MB (17.4%) |
| 도봉집 Lite | 12.6초 | 65.9MB (31.1%) | 1.99초 | 40.0초 | 11.6MB (17.4%) |
| B | 1.99초 | 69.2MB (32.7%) | 2.00초 | 39.8초 | 11.6MB (17.3%) |
| N | 14.7초 | 65.6MB (31.0%) | 2.14초 | 49.2초 | 11.6MB (17.4%) |
| 7-Zip | 14.8초 | 65.6MB (31.0%) | 2.10초 | 41.8초 | 11.6MB (17.4%) |

</details>

ZIP 압축은 B가 가장 빠르고 Full이 그다음입니다. Lite도 기본 단계인 '알아서'로 압축하면 12.6초가 아니라 3.00초 걸립니다(크기는 70.4MB, 33.2%).

- ZIP 풀기는 Full이 가장 빨랐지만, 도봉집이 빨라져서가 아닙니다. 1.9.1을 쟀을 때는 7-Zip이 1.23초로 가장 빨랐고 Full은 1.32초였습니다. 이번에는 백신이 7-Zip이 푼 파일도 다른 프로그램의 것만큼 검사한 것으로 보입니다.
- 7z는 두 번씩만 쟀고 같은 프로그램도 10초 안팎까지 달라져서, B와 도봉집, 7-Zip은 비슷한 것으로 봅니다.

## 설치

[Releases](https://github.com/rnrehddl123/dobongzip/releases/latest)에서 하나를 받습니다. Windows 11(64비트)용이고, 관리자 권한은 필요 없습니다.

- **Lite** (`DobongZip-버전.exe`): 파일 하나입니다. 받아서 실행합니다.
- **Full** (`DobongZip-full-버전.zip`): ZIP을 더 빠르게 다루는 부품과 Pretendard 글꼴이 함께 들어 있습니다. 압축을 모두 풀고 안의 `DobongZip.exe`를 실행합니다.
- **포터블** (`DobongZip-portable-버전.zip`): 설치하지 않고 쓰는 Full입니다. 압축을 모두 풀어 USB 같은 곳에 두면, 설정과 기록, 임시 파일을 모두 그 폴더 안에만 두고 레지스트리에는 아무것도 쓰지 않습니다. 설치와 탐색기 메뉴, 기본 앱, 자동 업데이트는 쓸 수 없습니다. 새 버전이 나왔는지는 설정에서 켰을 때만 확인합니다. FFmpeg는 들어 있지 않고, 받겠다고 하면 같은 폴더의 `tools\ffmpeg`에 놓입니다.
- **명령줄(CLI)** (`dz-버전.exe`): 설치 없이 파일 하나로 쓰는 콘솔 프로그램입니다. 고속 ZIP 코덱이 들어 있어 별도 DLL 없이 Full 속도로 동작합니다. `dz --help`나 `dz schema`로 명령과 옵션을 볼 수 있습니다.

`dz-codec.dll`과 `latest.txt`는 프로그램이 알아서 받는 파일이라 따로 받지 않아도 됩니다.

Lite를 쓰다가도 업데이트할 때나 설정의 **일반 > 정보**에서 Full로 바꿀 수 있습니다. 부품은 이 저장소의 Releases에서, 글꼴은 만든 사람이 안내하는 곳에서 받고, 원래 파일과 똑같을 때만 씁니다.

코드 서명이 없어서 "Windows의 PC 보호" 화면이 뜰 수 있습니다. 그때는 **추가 정보**를 누르고 **실행**을 누르면 됩니다.

## 아직 안 되는 것

- ALZ, EGG 압축파일과 DRM이 걸린 전자책, MOBI는 열지 못합니다.
- EPUB의 세로쓰기는 가로로 나옵니다.
- PDF에서 글자를 고르거나 찾을 수 없습니다.

## 빌드

Rust(MSVC 툴체인)와 PowerShell 7이 필요합니다.

```powershell
cargo build --release      # target\release\DobongZip.exe, target\release\dz.exe
.\scripts\check.ps1 -Tests all
```

코드의 구조와 시험하는 방법은 [CONTRIBUTING.md](CONTRIBUTING.md)에 있습니다.

## 라이선스

도봉집의 소스 코드는 [MIT 라이선스](LICENSE)를 따릅니다. 함께 들어 있거나 쓰는 것은 각자의 라이선스를 따릅니다.

| 이름 | 라이선스 | 어떻게 쓰는지 |
| --- | --- | --- |
| [7-Zip](https://www.7-zip.org) 26.07의 `7z.dll` | [GNU LGPL, 일부 BSD, unRAR 제한](crates/engine/assets/7-Zip-License.txt) | 고치지 않고 exe에 넣음 |
| [windows-rs](https://github.com/microsoft/windows-rs), Rust 표준 라이브러리 | [MIT](crates/app/assets/Rust-License.txt) | exe에 들어감 |
| [zlib-rs](https://github.com/trifectatechfoundation/zlib-rs) | [Zlib](crates/app/assets/Zlib-rs-License.txt) | `dz-codec.dll`(Full 또는 선택 시 받음)과 `dz.exe`에 들어감 |
| [Pretendard](https://github.com/orioncactus/pretendard) | [SIL OFL 1.1](crates/app/assets/Pretendard-License.txt) | Full에 들어 있거나, 사용자가 고르면 받음 |
| [FFmpeg](https://ffmpeg.org) | GNU GPL 3 | 사용자가 고르면 gyan.dev의 빌드를 받음 |
| [libarchive](https://github.com/libarchive/libarchive)의 시험용 RAR 파일 | [BSD 2-Clause](crates/engine/tests/data/README.txt) | 테스트에만 씀 |

7-Zip의 RAR 코드에는 RAR 압축 프로그램을 만드는 데 쓸 수 없다는 제한이 있습니다. 다른 `7z.dll`로 바꿔 쓰는 방법은 프로그램의 라이선스 화면에 적혀 있습니다.
