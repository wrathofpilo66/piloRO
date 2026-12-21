#!/usr/bin/env bash
# Builds PlayRO for Android (arm64, Android 12+): BUILDING.md "Android", docs/modern/and.md.
# Usage: android/build.sh [servers|host|package|all]   (default: all = servers host package)
#        android/build.sh gamedata [ZIP]   the shared game-data zip friends extract into Download (below)
#   servers  android/servers/build-servers.sh: libnostalre-{login,char,map,sqlite}.so + libc++_shared.so
#   host     cargo ndk build of android/host (libplayro.so: the servers in-process + nostalRE's client) against them
#   package  the APK: PlayROActivity (javac + d8), the manifest and icon (aapt2), lib/arm64-v8a/*.so (stripped),
#            assets/payload.tar (server data: conf/db/npc + ios/server-data + the empty ragnarok.db; hud/; english/;
#            extra-data/), zipalign, apksigner with the local keystore (below)
# Env: PLAYRO_BUILD (the build's name: the APK's file name and versionName; default "dev"), NOSTALRE_ANDROID_OUT
#      (default build/android), NOSTALRE_ANDROID_APK (the APK's path; default $OUT/PlayRO-<name>-android.apk),
#      NOSTALRE_ANDROID_HOST (the host crate's folder; default android/host), ANDROID_TARGET_SDK (default 34: the
#      cutout letterbox, see android/app/res/values/styles.xml), PLAYRO_ANDROID_KEYSTORE (default
#      ~/Library/Android/playro-keystore/playro.jks, made on first use; its password file beside it; never in git),
#      NOSTALRE_ANDROID_DEBUGGABLE=1 (android:debuggable, for adb run-as in tests; never for a friend's APK)
# The game files (data.grf, official_data.grf, BGM, System: 4.8 GB) cannot be in the APK (an APK must stay a 32-bit
# zip, under 4 GiB): `gamedata` makes (or finds cached) the shared game-data package, PlayRO-gamedata-g<N>.zip (gd:
# ios/scripts/build/gamedata.py; the same package as Windows': one PlayRO/ folder, stored, with DATA-VERSION) and
# hard-links it to ZIP. Extracted in Download it is Download/PlayRO, which the app reads (with All files access).
# By adb instead: android/push-game.sh.
set -euo pipefail
ANDROID_DIR="$(cd "$(dirname "$0")" && pwd)"
source "$ANDROID_DIR/../ios/scripts/common.sh"
source "$ANDROID_DIR/env.sh"
ANDROID_TARGET_SDK="${ANDROID_TARGET_SDK:-34}"
OUT="${NOSTALRE_ANDROID_OUT:-$BUILD/android}"
LIBS="${NOSTALRE_ANDROID_SERVERS:-$OUT/servers}/lib"
HOST_DIR="${NOSTALRE_ANDROID_HOST:-$ANDROID_DIR/host}"
CARGO_DIR="${NOSTALRE_ANDROID_CARGO:-$OUT/cargo}"
NAME="${PLAYRO_BUILD:-dev}"
APK="${NOSTALRE_ANDROID_APK:-$OUT/PlayRO-$NAME-android.apk}"
KEYSTORE="${PLAYRO_ANDROID_KEYSTORE:-$HOME/Library/Android/playro-keystore/playro.jks}"
PACKAGE=com.batteryshark.playro
step="${1:-all}"
mkdir -p "$OUT"

# resize src w h dst: exact WxH, macOS via sips, Linux via ImageMagick (convert/magick)
resize() {
	local src="$1" w="$2" h="$3" dst="$4"
	if [ "$(uname)" = Darwin ]; then
		sips -z "$w" "$h" "$src" --out "$dst" >/dev/null
	elif command -v convert >/dev/null 2>&1; then
		convert "$src" -resize "${w}x${h}!" "$dst" >/dev/null
	elif command -v magick >/dev/null 2>&1; then
		magick "$src" -resize "${w}x${h}!" "$dst" >/dev/null
	else
		echo "no image resizer (sips/convert/magick) for $dst" >&2; exit 1
	fi
}

# sha256_file path: prints hex digest, macOS via shasum, Linux via sha256sum
sha256_file() {
	if command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | cut -d' ' -f1
	else
		sha256sum "$1" | cut -d' ' -f1
	fi
}

do_servers() {
	"$ANDROID_DIR/servers/build-servers.sh"
}

do_host() {
	[ -f "$LIBS/libnostalre-map.so" ] || { echo "android/build.sh servers first" >&2; exit 1; }
	command -v cargo-ndk >/dev/null || { echo "no cargo-ndk (cargo install cargo-ndk --locked): BUILDING.md" >&2; exit 1; }
	cd "$HOST_DIR"
	PLAYRO_BUILD="$NAME" NOSTALRE_SERVER_LIBS="$LIBS" CARGO_TARGET_DIR="$CARGO_DIR" \
		cargo ndk -t arm64-v8a -P "$ANDROID_API" build --release
	ls -la "$CARGO_DIR/aarch64-linux-android/release/libplayro.so"
}

# rAthena's data as ios/scripts/package.sh packs it (committed conf/db/npc + import/ from import-tmpl, an empty
# ragnarok.db from the schema), made once per server revision
server_data() {
	local data="$OUT/server-data" rev
	rev="$(git -C "$RATHENA" rev-parse HEAD)"
	if [ "$(cat "$data/REVISION" 2>/dev/null)" != "$rev" ]; then
		echo "== server data for $rev"
		rm -rf "$data"
		mkdir -p "$data/stage"
		git -C "$RATHENA" ls-files -z conf db npc | (cd "$RATHENA" && tar --null -T - -cf -) | tar -xf - -C "$data/stage"
		for tmpl in "$data/stage/conf/import-tmpl" "$data/stage/conf/msg_conf/import-tmpl" "$data/stage/db/import-tmpl"; do
			[ -d "${tmpl%-tmpl}" ] || cp -r "$tmpl" "${tmpl%-tmpl}"
		done
		local sql="$RATHENA/sql-files"
		python3 -I "$RATHENA/tools/mysql2sqlite.py" \
			"$sql/main.sql" "$sql/logs.sql" "$sql/web.sql" "$sql/roulette_default_data.sql" \
			| sqlite3 -bail "$data/ragnarok.db" >/dev/null
		echo "tables: $(sqlite3 "$data/ragnarok.db" "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'")"
		echo "$rev" > "$data/REVISION"
	fi
}

# the payload the host unpacks into internal storage (android/host/src/payload.rs)
payload() {
	local p="$OUT/payload" data="$OUT/server-data"
	rm -rf "$p"
	mkdir -p "$p/server"
	local server="$p/server"
	cp -R "$data/stage/conf" "$data/stage/db" "$data/stage/npc" "$server/"
	cp "$data/ragnarok.db" "$server/ragnarok.db"
	# the bundle's server data (ios/server-data), as package.sh and mac/build.sh add it
	cp -R "$PROJECT/ios/server-data/npc/" "$server/npc/"
	cat "$PROJECT/ios/server-data/map_conf.append.txt" >> "$server/conf/import/map_conf.txt"
	cat "$PROJECT/ios/server-data/scripts_custom.append.txt" >> "$server/npc/scripts_custom.conf"
	cat "$PROJECT/ios/server-data/battle_conf.append.txt" >> "$server/conf/import/battle_conf.txt"
	cat "$PROJECT/ios/server-data/packet_conf.append.txt" >> "$server/conf/import/packet_conf.txt"
	cat "$PROJECT/ios/server-data/db/import/map_index.append.txt" >> "$server/db/import/map_index.txt"
	cp "$PROJECT/ios/server-data/db/import/map_cache.dat" "$server/db/import/map_cache.dat"
	for f in quest_db.yml achievement_db.yml item_db.yml; do
		if [ -f "$PROJECT/ios/server-data/db/import/$f" ]; then cp "$PROJECT/ios/server-data/db/import/$f" "$server/db/import/$f"; fi
	done
	# Android may end a background app without a word: the map server saves online characters every 60 s (as the
	# Deck and the Mac), besides the host's save when the app leaves the screen
	printf '// PlayRO Android (android/build.sh): save online characters every 60 s\nautosave_time: 60\n' \
		>> "$server/conf/import/map_conf.txt"
	# the iOS HUD's art (the client reads NOSTALRE_HUD_DIR)
	mkdir -p "$p/hud"
	cp "$IOS_DIR"/assets/hud/*.png "$p/hud/"
	# the English translation (ios/scripts/build-english.sh), as the Mac carries it: a friend's phone has no import
	local english="$BUILD/english/game-data/data"
	if [ -d "$english" ]; then
		mkdir -p "$p/english"
		cp -R "$english" "$p/english/data"
		echo "english: $(find "$p/english/data" -type f | wc -l | tr -d ' ') files"
	else
		echo "warning: no $english (ios/scripts/build-english.sh): the app shows the kRO data's Korean names" >&2
	fi
	copy_extra_data "$p"
	echo "payload: $(find "$p" -type f | wc -l | tr -d ' ') files, $(du -sh "$p" | cut -f1)"
}

keystore() {
	if [ ! -f "$KEYSTORE" ]; then
		mkdir -p "$(dirname "$KEYSTORE")"
		chmod 700 "$(dirname "$KEYSTORE")"
		local pass
		pass="$(openssl rand -hex 24)"
		printf '%s\n' "$pass" > "$KEYSTORE.pass"
		chmod 600 "$KEYSTORE.pass"
		"$JAVA_HOME/bin/keytool" -genkeypair -keystore "$KEYSTORE" -storepass:file "$KEYSTORE.pass" \
			-alias playro -keyalg RSA -keysize 4096 -validity 36500 -dname "CN=PlayRO" >/dev/null 2>&1
		chmod 600 "$KEYSTORE"
		echo "keystore made: $KEYSTORE (password in $KEYSTORE.pass; keep both: an update must be signed by the same key)"
	fi
}

do_package() {
	local so="$CARGO_DIR/aarch64-linux-android/release/libplayro.so"
	[ -f "$so" ] || { echo "android/build.sh host first" >&2; exit 1; }
	server_data
	payload
	local work="$OUT/apk"
	rm -rf "$work"
	mkdir -p "$work/assets" "$work/lib/arm64-v8a" "$work/classes" "$work/res-flat"

	echo "== java (PlayROActivity)"
	"$JAVA_HOME/bin/javac" --release 11 -nowarn -classpath "$ANDROID_JAR" -d "$work/classes" \
		"$ANDROID_DIR"/app/java/com/batteryshark/playro/*.java
	"$BUILD_TOOLS/d8" --release --min-api "$ANDROID_API" --lib "$ANDROID_JAR" --output "$work" \
		$(find "$work/classes" -name '*.class')

	echo "== resources"
	local res="$work/res"
	cp -R "$ANDROID_DIR/app/res" "$res"
	# ic: the legacy launcher icon (the iOS app's) per density, and the adaptive icon (Android 8+): the Poring as the
	# foreground inside the 66 dp safe zone, the Prontera field as the background, 108 dp layers per density
	local icon="$OUT/icon-1024.png"
	if [ ! -f "$icon" ] || [ "$IOS_DIR/assets/app-icon-source.png" -nt "$icon" ]; then
		if [ "$(uname)" = Darwin ]; then
			xcrun swift "$IOS_DIR/scripts/upscale-icon.swift" "$IOS_DIR/assets/app-icon-source.png" "$icon" 1024
		else
			convert "$IOS_DIR/assets/app-icon-source.png" -resize "1024x1024!" "$icon" 2>/dev/null \
				|| magick "$IOS_DIR/assets/app-icon-source.png" -resize "1024x1024!" "$icon"
		fi
	fi
	for d in mdpi:48:108 hdpi:72:162 xhdpi:96:216 xxhdpi:144:324 xxxhdpi:192:432; do
		local dir="$res/mipmap-${d%%:*}" px="${d#*:}"
		mkdir -p "$dir"
		resize "$icon" "${px%%:*}" "${px%%:*}" "$dir/ic_launcher.png"
		resize "$IOS_DIR/assets/app-icon-android-foreground.png" "${px##*:}" "${px##*:}" "$dir/ic_launcher_foreground.png"
		resize "$IOS_DIR/assets/app-icon-android-background.png" "${px##*:}" "${px##*:}" "$dir/ic_launcher_background.png"
	done
	mkdir -p "$res/mipmap-anydpi-v26"
	cat > "$res/mipmap-anydpi-v26/ic_launcher.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@mipmap/ic_launcher_background" />
    <foreground android:drawable="@mipmap/ic_launcher_foreground" />
</adaptive-icon>
XML
	"$BUILD_TOOLS/aapt2" compile --dir "$res" -o "$work/res-flat/res.zip"

	echo "== payload"
	tar -C "$OUT/payload" --no-xattrs --format ustar -cf "$work/assets/payload.tar" . 2>/dev/null \
		|| COPYFILE_DISABLE=1 tar -C "$OUT/payload" -cf "$work/assets/payload.tar" .
	local sha
	sha="$(sha256_file "$work/assets/payload.tar" | cut -c1-16)"
	printf '%s-%s\n' "$NAME" "$sha" > "$work/assets/payload.stamp"

	echo "== link"
	# versionCode: minutes since 2026-01-01 (rises with every build, so an update installs over the last one)
	local code=$(( ( $(date +%s) - 1767225600 ) / 60 ))
	# NOSTALRE_ANDROID_DEBUGGABLE=1: android:debuggable (adb run-as reads the app's internal files: tests only)
	local debuggable=()
	[ "${NOSTALRE_ANDROID_DEBUGGABLE:-}" = 1 ] && debuggable=(--debug-mode)
	"$BUILD_TOOLS/aapt2" link -o "$work/unsigned.apk" -I "$ANDROID_JAR" \
		--manifest "$ANDROID_DIR/app/AndroidManifest.xml" \
		--min-sdk-version "$ANDROID_API" --target-sdk-version "$ANDROID_TARGET_SDK" \
		--version-code "$code" --version-name "$NAME" ${debuggable[@]+"${debuggable[@]}"} \
		-A "$work/assets" "$work/res-flat/res.zip"
	for f in libnostalre-login.so libnostalre-char.so libnostalre-map.so libnostalre-sqlite.so libc++_shared.so; do
		"$NDK_BIN/llvm-strip" --strip-unneeded -o "$work/lib/arm64-v8a/$f" "$LIBS/$f"
	done
	"$NDK_BIN/llvm-strip" --strip-unneeded -o "$work/lib/arm64-v8a/libplayro.so" "$so"
	(cd "$work" && zip -q -r unsigned.apk classes.dex lib)

	echo "== align + sign"
	keystore
	"$BUILD_TOOLS/zipalign" -f -P 16 4 "$work/unsigned.apk" "$work/aligned.apk"
	mkdir -p "$(dirname "$APK")"
	"$BUILD_TOOLS/apksigner" sign --ks "$KEYSTORE" --ks-pass "file:$KEYSTORE.pass" --ks-key-alias playro \
		--out "$APK" "$work/aligned.apk"
	"$BUILD_TOOLS/apksigner" verify "$APK"
	rm -f "$APK.idsig"
	rm -rf "$work/classes" "$work/res" "$work/res-flat" "$work/lib" "$work/unsigned.apk" "$work/aligned.apk"
	echo "versionCode $code, versionName $NAME, target-sdk $ANDROID_TARGET_SDK, min-sdk $ANDROID_API"
	ls -la "$APK"
	echo "apk sha256: $(sha256_file "$APK")"
	echo "Packaged: $APK"
}

do_gamedata() {
	python3 -I "$IOS_DIR/scripts/build/gamedata.py" make ${1:+"$1"}
}

case "$step" in
	servers) do_servers ;;
	host) do_host ;;
	package) do_package ;;
	all) do_servers; do_host; do_package ;;
	gamedata) do_gamedata "${2:-}" ;;
	*) echo "unknown step: $step" >&2; exit 2 ;;
esac
