# 도봉집 (DobongZip)

압축파일을 풀고, 안에 든 사진·만화·동영상을 풀지 않고 바로 보고, 전자책과 PDF도 읽는 Windows 프로그램입니다. Rust로 만들었고 exe 하나로 동작합니다.

*DobongZip is an archiver for Windows that also shows the pictures, comics and videos inside archives without unpacking them, and reads EPUB, TXT and PDF files. It is written in Rust, comes as a single exe, and speaks Korean and English.*

![첫 화면](docs/images/home.png)

| 만화책 | 전자책 | 동영상 |
| --- | --- | --- |
| ![만화책](docs/images/comic.png) | ![전자책](docs/images/book.png) | ![동영상](docs/images/video.png) |

## 기능

- **압축**: ZIP, 7z, RAR, TAR 등을 풉니다. 제대로 다 풀렸을 때만 원본을 지우는 "풀고 삭제"가 있습니다. 새로 만들 수 있는 것은 ZIP과 7z입니다.
- **사진과 만화책**: 압축파일 안의 사진을 바로 봅니다. 두 쪽 보기, 책장 넘기기, 이어 읽기, 바랜 스캔본을 또렷하게 보기를 지원합니다.
- **전자책과 PDF**: EPUB과 TXT를 직접 조판해 보여 줍니다. 목차, 책갈피, 찾기, 루비를 지원합니다. PDF는 쪽을 넘겨 보는 것만 됩니다.
- **동영상**: 압축파일 안의 동영상을 자막(SRT, VTT, SMI, ASS)과 함께 재생합니다. Windows가 재생하지 못하는 형식에는 FFmpeg를 씁니다. 없으면 받을지 물어봅니다.
- **사진과 동영상의 정보**: Tab 키를 누르면 촬영 정보(EXIF), AI로 만든 그림의 프롬프트와 시드, 동영상의 코덱과 비트레이트를 보여 줍니다. 항목마다 따로, 또는 한꺼번에 복사할 수 있습니다.
- **자동 업데이트**: 만든 사람의 키로 서명된 새 버전만 설치합니다.

## 설치

[Releases](https://github.com/rnrehddl123/dobongzip/releases/latest)에서 하나를 받습니다. Windows 11(64비트)용이고, 관리자 권한은 필요 없습니다.

- **Lite** (`DobongZip-버전.exe`): 이 파일 하나로 모든 기능을 씁니다. 받아서 실행합니다.
- **Full** (`DobongZip-full-버전.zip`): ZIP을 더 빠르게 다루는 부품과 Pretendard 글꼴이 함께 들어 있습니다. 압축을 모두 풀고 안의 `DobongZip.exe`를 실행합니다.

Lite를 쓰다가도 업데이트할 때나 설정의 **일반 > 정보**에서 Full로 바꿀 수 있습니다. 부품은 이 저장소의 Releases에서, 글꼴은 만든 사람이 안내하는 곳에서 받고, 원래 파일과 똑같을 때만 씁니다.

코드 서명이 없어서 "Windows의 PC 보호" 화면이 뜰 수 있습니다. 그때는 **추가 정보**를 누르고 **실행**을 누르면 됩니다.

## 아직 안 되는 것

- ALZ, EGG 압축파일과 DRM이 걸린 전자책, MOBI는 열지 못합니다.
- EPUB의 세로쓰기는 가로로 나옵니다.
- PDF에서 글자를 고르거나 찾을 수 없습니다.

## 빌드

Rust(MSVC 툴체인)와 PowerShell 7이 필요합니다.

```powershell
cargo build --release      # target\release\DobongZip.exe
.\scripts\check.ps1 -Tests all
```

코드의 구조와 시험하는 방법은 [CONTRIBUTING.md](CONTRIBUTING.md)에 있습니다.

## 라이선스

도봉집의 소스 코드는 [MIT 라이선스](LICENSE)를 따릅니다. 함께 들어 있거나 쓰는 것은 각자의 라이선스를 따릅니다.

| 이름 | 라이선스 | 어떻게 쓰는지 |
| --- | --- | --- |
| [7-Zip](https://www.7-zip.org) 26.06의 `7z.dll` | [GNU LGPL, 일부 BSD, unRAR 제한](crates/engine/assets/7-Zip-License.txt) | 고치지 않고 exe에 넣음 |
| [windows-rs](https://github.com/microsoft/windows-rs), Rust 표준 라이브러리 | [MIT](crates/app/assets/Rust-License.txt) | exe에 들어감 |
| [zlib-rs](https://github.com/trifectatechfoundation/zlib-rs) | [Zlib](crates/app/assets/Zlib-rs-License.txt) | `dz-codec.dll`에 들어감. 이 파일은 Full에 들어 있거나, 사용자가 고르면 받음 |
| [Pretendard](https://github.com/orioncactus/pretendard) | [SIL OFL 1.1](crates/app/assets/Pretendard-License.txt) | Full에 들어 있거나, 사용자가 고르면 받음 |
| [FFmpeg](https://ffmpeg.org) | GNU GPL 3 | 사용자가 고르면 gyan.dev의 빌드를 받음 |
| [libarchive](https://github.com/libarchive/libarchive)의 시험용 RAR 파일 | [BSD 2-Clause](crates/engine/tests/data/README.txt) | 테스트에만 씀 |

7-Zip의 RAR 코드에는 RAR 압축 프로그램을 만드는 데 쓸 수 없다는 제한이 있습니다. 다른 `7z.dll`로 바꿔 쓰는 방법은 프로그램의 라이선스 화면에 적혀 있습니다.
