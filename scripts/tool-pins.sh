# Source-only platform and verified release pins. No executable is run here.
tool_sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
platform_pins() {
  case "$(uname -s)" in
    Darwin) OS=darwin; RUST_OS=apple-darwin ;;
    Linux) OS=linux; RUST_OS=unknown-linux-gnu ;;
    *) echo 'Unsupported OS; only macOS and Linux are supported' >&2; return 1 ;;
  esac
  case "$(uname -m)" in
    arm64|aarch64) CPU=arm64; RUST_CPU=aarch64 ;;
    x86_64|amd64) CPU=x64; RUST_CPU=x86_64 ;;
    *) echo 'Unsupported CPU; only arm64 and x86_64 are supported' >&2; return 1 ;;
  esac
  PLATFORM=$OS-$CPU
  RUST_TARGET=$RUST_CPU-$RUST_OS
  BEND_VERSION=2.0.41
  case "$PLATFORM" in
    darwin-arm64)
      ARCHIVE_SHA256=b3a18025cd441230238c7e973703732686761b7d6dc7a365397174865606d8b9
      BEND_SHA256=5232612300a22fb2ed7e3c7e0dad1f6c0b55253bbe6bfd7d28f912ac577ae137 ;;
    darwin-x64)
      ARCHIVE_SHA256=af6e3ebd4b4c57104af06539f8b0ba6db18762a355a423dbbe667dce52bfde08
      BEND_SHA256=4817261bcccb426f209f2a0abc72fb095b72a0fee2fe8f3891ade3b7b3e0ee5f ;;
    linux-arm64)
      ARCHIVE_SHA256=1e4b6a30b60b5f0186d69230a3d1ffacf7fb01d00e40573880a0c44e6074ee00
      BEND_SHA256=393fc1ee5f36888aa3e618b6635f782399d45aa69b6958644d00072f39c0b66f ;;
    linux-x64)
      ARCHIVE_SHA256=dd76436bd4f9fca944ca3a9afe5c4bfeb1d0049ec82186f174da470ffb73e25b
      BEND_SHA256=35aed5ddaea34dafe308a1d8a4e8afef00707719d8a5faff3a0fcc293507e028 ;;
  esac
  [ "$BEND_SHA256" != UNQUALIFIED ] || { echo 'Platform binary digest acquisition unfinished' >&2; return 1; }
}
