#!/usr/bin/env bash
# Toolchain installer for ForgeCI (idempotent, run as root).
# Installs: rust (standalone dist), gradle 8, flutter (tarball), android sdk bits,
# and writes /etc/forgeci/env consumed by the systemd unit.
# NOTE: this box has broken IPv6 (AAAA preferred, no connectivity) -> all curl
# calls force -4. The gai.conf fix handles non-curl clients (java, apt).
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
SDK=/opt/android-sdk
ETC=/etc/forgeci
mkdir -p "$ETC"

echo "== apt base packages + native build deps for rust desktop crates =="
apt-get update -qq || echo "WARN: apt update failed (usually egress-network flakiness; try switching the mirror in /etc/apt/sources.list.d/ubuntu.sources)"
apt-get install -y -qq git curl unzip zip xz-utils ca-certificates \
  openjdk-21-jdk-headless pkg-config libssl-dev libfontconfig1-dev \
  libasound2-dev libudev-dev libx11-dev libxcursor-dev libxrandr-dev \
  libxi-dev libxkbcommon-dev libwayland-dev libglib2.0-dev libxcb1-dev \
  zlib1g-dev >/dev/null || true
for c in git curl unzip zip java python3 pkg-config; do command -v $c >/dev/null || { echo "ERROR: $c missing"; exit 1; }; done

echo "== rust (standalone dist tarball, version from stable manifest) =="
if [ -x /opt/rust/bin/cargo ]; then
  echo "cargo already installed: $(/opt/rust/bin/cargo --version)"
else
  RUST_URL=$(curl -4 -fsSL https://static.rust-lang.org/dist/channel-rust-stable.toml | python3 -c "
import re, sys
t = sys.stdin.read()
sec = re.search(r'\[pkg\.rust\.target\.x86_64-unknown-linux-gnu\](.*?)(?=\n\[|\Z)', t, re.S).group(1)
print(re.search(r'^xz_url\s*=\s*\"([^\"]+)\"', sec, re.M).group(1))")
  echo "-- downloading $RUST_URL --"
  curl -4 -fsSL -o /tmp/rust-dist.tar.xz "$RUST_URL"
  rm -rf /tmp/rust-dist && mkdir -p /tmp/rust-dist
  tar -xJf /tmp/rust-dist.tar.xz -C /tmp/rust-dist --strip-components=1
  sh /tmp/rust-dist/install.sh --prefix=/opt/rust --without=rust-docs >/dev/null
  rm -rf /tmp/rust-dist.tar.xz /tmp/rust-dist
fi
/opt/rust/bin/cargo --version
/opt/rust/bin/rustc --version

echo "== gradle 8 (bootstrap for projects without wrapper) =="
if [ ! -x /opt/gradle/bin/gradle ]; then
  # CN mirrors first (official Fastly CDN is throttled to ~30KB/s here)
  gradle_fetch() {
    for u in https://mirrors.cloud.tencent.com/gradle/gradle-8.14.2-bin.zip \
             https://mirrors.huaweicloud.com/gradle/gradle-8.14.2-bin.zip \
             https://services.gradle.org/distributions/gradle-8.14.2-bin.zip; do
      echo "-- trying $u"
      curl -4 -fsSL --connect-timeout 8 -o /tmp/gradle-bin.zip "$u" && return 0
    done
    return 1
  }
  gradle_fetch || { echo "ERROR: cannot download gradle"; exit 1; }
  unzip -q /tmp/gradle-bin.zip -d /opt
  mv /opt/gradle-8.14.2 /opt/gradle
  rm -f /tmp/gradle-bin.zip
fi
echo "gradle: $(/opt/gradle/bin/gradle --version | grep '^Gradle' | head -1)"

echo "== flutter (official tarball under /opt; snap build refuses system users) =="
if [ ! -x /opt/flutter/bin/flutter ]; then
  ARCHIVE=$(curl -4 -fsSL \
    https://storage.flutter-io.cn/flutter_infra_release/releases/releases_linux.json | python3 -c "
import json, sys
d = json.load(sys.stdin)
h = d['current_release']['stable']
r = [x for x in d['releases'] if x['hash'] == h and x['channel'] == 'stable'][0]
print(r['archive'])")
  echo "-- downloading $ARCHIVE --"
  flutter_fetch() {
    for base in https://storage.flutter-io.cn/flutter_infra_release/releases \
                https://storage.googleapis.com/flutter_infra_release/releases; do
      curl -4 -fsSL --connect-timeout 8 -o /tmp/flutter.tar.xz "$base/$ARCHIVE" && return 0
    done
    return 1
  }
  flutter_fetch || { echo "ERROR: cannot download flutter"; exit 1; }
  rm -rf /opt/flutter
  tar -xJf /tmp/flutter.tar.xz -C /opt
  rm -f /tmp/flutter.tar.xz
fi
# cache dirs inside the sdk must be writable by the build user
chown -R forgeci:forgeci /opt/flutter
sudo -u forgeci -H /opt/flutter/bin/flutter --version 2>&1 | head -1 || true

echo "== android sdk =="
if [ ! -d "$SDK/cmdline-tools/latest" ]; then
  mkdir -p "$SDK"
  curl -4 -fsSL -o /tmp/clt.zip \
    https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip
  rm -rf /tmp/clt && unzip -q /tmp/clt.zip -d /tmp/clt
  mkdir -p "$SDK/cmdline-tools"
  mv /tmp/clt/cmdline-tools "$SDK/cmdline-tools/latest"
  rm -f /tmp/clt.zip
fi
if [ ! -f "$SDK/licenses/android-sdk-license" ]; then
  echo "-- accepting sdk licenses --"
  yes | "$SDK/cmdline-tools/latest/bin/sdkmanager" --licenses >/dev/null || true
fi
# base bits; AGP auto-installs further platforms/build-tools on demand
"$SDK/cmdline-tools/latest/bin/sdkmanager" "platform-tools" \
  "platforms;android-35" "build-tools;35.0.0" >/dev/null 2>&1 || true
echo "sdk platforms: $(ls "$SDK/platforms" 2>/dev/null | tr '\n' ' ')"
echo "sdk build-tools: $(ls "$SDK/build-tools" 2>/dev/null | tr '\n' ' ')"

# AGP may auto-download missing components at build time -> forgeci must write
chown -R forgeci:forgeci "$SDK"

echo "== env file $ETC/env =="
JH="$(dirname "$(dirname "$(readlink -f "$(which java)")")")"
cat > "$ETC/env" <<EOF
# sourced by forgeci.service (EnvironmentFile)
ANDROID_HOME=$SDK
ANDROID_SDK_ROOT=$SDK
JAVA_HOME=$JH
FLUTTER_STORAGE_BASE_URL=https://storage.flutter-io.cn
PUB_HOSTED_URL=https://pub.flutter-io.cn
NPM_CONFIG_REGISTRY=https://registry.npmmirror.com
PATH=/opt/rust/bin:/opt/flutter/bin:/opt/gradle/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
EOF
chown root:forgeci "$ETC/env"
chmod 0640 "$ETC/env"
cat "$ETC/env"

echo "== toolchains ready =="
