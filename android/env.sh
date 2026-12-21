# The Android toolchain (sourced by android/*.sh): BUILDING.md "Android". Everything lives outside the repo:
#   ~/Library/Android/sdk (macOS) or ~/Android/Sdk (Linux)  (ANDROID_HOME): cmdline-tools, platform-tools,
#   build-tools, platforms, ndk, emulator
#   a JDK (apksigner, sdkmanager): JAVA_HOME, else Homebrew's openjdk@21 on macOS / system Java on Linux
if [ "$(uname)" = Darwin ]; then
	export ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
else
	export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
fi
export ANDROID_API="${ANDROID_API:-31}"          # minSdk: Android 12
export ANDROID_COMPILE_SDK="${ANDROID_COMPILE_SDK:-36}"   # android.jar the Java side compiles against
if [ -z "${ANDROID_NDK_HOME:-}" ]; then
	ANDROID_NDK_HOME="$(ls -d "$ANDROID_HOME"/ndk/* 2>/dev/null | sort -V | tail -1)"
fi
export ANDROID_NDK_HOME
[ -d "$ANDROID_NDK_HOME" ] || { echo "no NDK under $ANDROID_HOME/ndk (BUILDING.md, Android)" >&2; exit 1; }
if [ -z "${JAVA_HOME:-}" ] && [ "$(uname)" = Darwin ] && [ -d /opt/homebrew/opt/openjdk@21 ]; then
	export JAVA_HOME=/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home
fi
BUILD_TOOLS="${ANDROID_BUILD_TOOLS:-$(ls -d "$ANDROID_HOME"/build-tools/* 2>/dev/null | sort -V | tail -1)}"
ANDROID_JAR="$ANDROID_HOME/platforms/android-$ANDROID_COMPILE_SDK/android.jar"
if [ "$(uname)" = Darwin ]; then
	NDK_HOST="darwin-x86_64"
else
	NDK_HOST="linux-x86_64"
fi
NDK_BIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$NDK_HOST/bin"
ANDROID_SYSROOT="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$NDK_HOST/sysroot"
CC_ANDROID="$NDK_BIN/aarch64-linux-android$ANDROID_API-clang"
CXX_ANDROID="$NDK_BIN/aarch64-linux-android$ANDROID_API-clang++"
NM_ANDROID="$NDK_BIN/llvm-nm"
