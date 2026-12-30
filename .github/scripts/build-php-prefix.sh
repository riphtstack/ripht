#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: build-php-prefix.sh --recipe FILE --spc DIR --work DIR --out DIR
       build-php-prefix.sh --staging-deps

Builds the static PHP prefix a recipe describes, linked against the system
iconv, and packages it with its build lock, license notices, LGPL sources,
the static-php-cli overlay it was built with, and the resolved dependencies
of the ripht-prefix staging tool.

  --recipe FILE  runtime recipe: .github/php-prefix/recipe.<platform>-<branch>.json
  --spc DIR      static-php-cli checkout at the commit crates/ripht-build/src/spc-sha pins
  --work DIR     scratch directory: source overrides, staging, and the packaged
                 php-prefix-<platform>-<php version>.tar.gz with its .sha256
  --out DIR      artifact directory to create: php/, provider-licenses/,
                 licenses/, sources/, provider-overlay/, stage.json,
                 ripht-recipe.json, ripht-prefix.deps
  --staging-deps print the ripht-prefix dependency list that
                 ripht-prefix.deps records, as this checkout resolves it, and exit

Prints "BUILD-OK <out>" once the artifact is packaged.
EOF
}

fail() {
  echo "build-php-prefix: $*" >&2
  exit 1
}

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)

# ripht-prefix writes the prefix's archives, so a dependency version or feature
# it resolves can change their bytes. Path dependencies print without their
# checkout location; repeats marked (*) collapse into one line.
staging_deps() {
  (cd "$repo" && cargo tree --locked -p ripht-build --features cli -e normal --prefix none --format '{p} [{f}]') |
    sed -E 's/ \(\/[^)]*\)//; s/ \(\*\)$//' | LC_ALL=C sort -u
}

recipe='' spc='' work='' out=''
while [ $# -gt 0 ]; do
  case $1 in
    --staging-deps)
      staging_deps
      exit 0
      ;;
    --recipe) recipe=${2:?--recipe needs a file} ;;
    --spc) spc=${2:?--spc needs a directory} ;;
    --work) work=${2:?--work needs a directory} ;;
    --out) out=${2:?--out needs a directory} ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      fail "unknown argument $1"
      ;;
  esac
  shift 2
done
[ -n "$recipe" ] && [ -n "$spc" ] && [ -n "$work" ] && [ -n "$out" ] || { usage >&2; fail "--recipe, --spc, --work and --out are required"; }
[ ! -e "$out" ] || fail "$out exists"

overlay=$repo/.github/php-prefix/spc-overlay
recipe=$(cd "$(dirname "$recipe")" && pwd)/$(basename "$recipe")
spc=$(cd "$spc" && pwd)
mkdir -p "$work" "$(dirname "$out")"
work=$(cd "$work" && pwd)
out=$(cd "$(dirname "$out")" && pwd)/$(basename "$out")
os=$(uname -s)
if [ "$os" = Darwin ]; then
  # Cargo builds against the deployment target in .cargo/config.toml; the
  # prefix's objects must not require a newer macOS.
  MACOSX_DEPLOYMENT_TARGET=$(sed -n 's/^MACOSX_DEPLOYMENT_TARGET = { value = "\([^"]*\)".*/\1/p' "$repo/.cargo/config.toml")
  [ -n "$MACOSX_DEPLOYMENT_TARGET" ] || fail "$repo/.cargo/config.toml sets no MACOSX_DEPLOYMENT_TARGET"
  export MACOSX_DEPLOYMENT_TARGET
fi

pinned=$(cat "$repo/crates/ripht-build/src/spc-sha")
head=$(git -C "$spc" rev-parse HEAD)
[ "$head" = "$pinned" ] || fail "$spc is at $head; static-php-cli is pinned to $pinned"

(cd "$spc" && composer install --no-dev --no-interaction --no-progress)

target_dir=${CARGO_TARGET_DIR:-target}
[[ $target_dir = /* ]] || target_dir=$repo/$target_dir
(cd "$repo" && cargo build --locked --release -p ripht-build --features cli --bin ripht-prefix)
ripht_prefix=$target_dir/release/ripht-prefix

# ripht-prefix craft writes each verified override afresh and refuses to overwrite one.
rm -rf "$work/staging"
mkdir -p "$work/sources" "$work/staging"
overrides=$(jq -r '.source_overrides | to_entries[] | "\(.key) \(.value.location)"' "$recipe") ||
  fail "$recipe has no readable source_overrides"
source_args=()
while read -r name location; do
  [ -n "$name" ] || continue
  [ -f "$work/sources/$name.archive" ] || curl -fsSL --retry 3 -o "$work/sources/$name.archive" "$location"
  source_args+=(--source "$name=$work/sources/$name.archive")
done <<< "$overrides"
"$ripht_prefix" craft --recipe "$recipe" --staging "$work/staging" ${source_args[@]+"${source_args[@]}"} > "$spc/craft.yml"
cat "$spc/craft.yml"

# static-php-cli reads the registry list at startup; craft.yml's extra-env is applied too late.
export SPC_REGISTRIES=$overlay/spc.registry.yml
if [ "$os" = Linux ]; then
  # env.ini defaults Linux to static musl. A glibc prefix names its target
  # and keeps the native GCC toolchain, whose C++ runtime is libstdc++.
  export SPC_TARGET=native-native-gnu
  export SPC_TOOLCHAIN='StaticPHP\Toolchain\GccNativeToolchain'
fi
php "$overlay/check.php" "$spc"
# A registry static-php-cli cannot read is only a warning, so each overlaid package is read back.
for package in libaom ext-iconv libxml2 xz postgresql; do
  (cd "$spc" && php bin/spc dev:info "$package" --json --no-interaction) |
    jq -e '.registry == "ripht-system-iconv" and ([.package | to_entries[] | select(.key | test("^depends(@(unix|linux|macos))?$")) | .value[]] | index("libiconv") == null)' > /dev/null ||
    fail "static-php-cli does not take $package from the overlay"
done
(cd "$spc" && php bin/spc dev:info ext-iconv --json --no-interaction) |
  jq -e '.package["php-extension"]["arg-type@unix"] == "with"' > /dev/null ||
  fail "static-php-cli does not configure ext-iconv --with-iconv"
for library in libxml2 sqlite; do
  (cd "$spc" && php bin/spc dev:dump-stages "$library" "$work/stages.json" --no-interaction > /dev/null)
  jq -e --arg library "$library" '.[$library].stages.build.class == ("Ripht\\SpcOverlay\\" + $library)' "$work/stages.json" > /dev/null ||
    fail "static-php-cli does not build $library with the overlay class"
done

(cd "$spc" && php bin/spc craft craft.yml --no-interaction)

for leftover in lib/libiconv.a lib/libcharset.a include/iconv.h; do
  [ ! -e "$spc/buildroot/$leftover" ] || fail "the build installed GNU libiconv: buildroot/$leftover"
done

version=$(jq -r '."spc-version"' "$spc/buildroot/build-manifest.json")
source_sha256=$(git -C "$spc" archive --format=tar HEAD | shasum -a 256 | cut -d' ' -f1)
if [ "$os" = Darwin ]; then
  compiler=$(xcrun -f clang) && [ -n "$compiler" ] || fail "xcrun finds no clang"
  sdk=$(xcrun --show-sdk-path) && [ -n "$sdk" ] || fail "xcrun finds no macOS SDK"
  platform_args=(--compiler "$compiler" --sdk "$sdk")
else
  # The platform identity refuses a symlinked compiler; static-php-cli builds with gcc.
  gcc=$(command -v gcc) || fail "no gcc on PATH"
  compiler=$(readlink -f "$gcc") && [ -n "$compiler" ] || fail "cannot resolve $gcc"
  platform_args=(--compiler "$compiler")
fi
mkdir "$out"
staging_deps > "$out/ripht-prefix.deps"
"$ripht_prefix" stage --recipe "$recipe" --workspace "$spc" \
  --provider-version "$version" --provider-source-commit "$head" \
  --provider-source-sha256 "$source_sha256" \
  "${platform_args[@]}" --out "$out/php" > "$out/stage.json"
cat "$out/stage.json"
jq -e .recipe "$out/stage.json" > "$out/ripht-recipe.json"

artifacts=$(jq -r '[.build_lock.artifacts[] | select(.kind != "tool") | .name] | join(",")' "$out/stage.json")
(cd "$spc" && php bin/spc dump-license "$artifacts" --no-interaction --dump-dir "$out/provider-licenses")
cp -R "$out/provider-licenses" "$out/licenses"
# php-src bundles code under its own licenses; each file keeps its path, with + for /.
(cd "$spc/source/php-src" && find . -type f \( -iname 'LICEN[CS]E*' -o -iname 'COPYING*' -o -name NOTICE \) -not -path '*/tests/*' | sort) |
  while read -r file; do
    cp "$spc/source/php-src/$file" "$out/licenses/php-src+$(printf '%s' "${file#./}" | tr / +)"
  done
# freetype's LICENSE.TXT defers to the FreeType License in docs/FTL.TXT.
freetype_sha=$(jq -r '.build_lock.artifacts[] | select(.name == "freetype") | .sha256' "$out/stage.json")
if [ -n "$freetype_sha" ]; then
  archive=$(find "$spc/downloads" -type f -exec shasum -a 256 {} + | awk -v sha="$freetype_sha" '$1 == sha && !found { print $2; found = 1 }')
  [ -n "$archive" ] || fail "no download of freetype has sha256 $freetype_sha"
  member=$(tar -tzf "$archive" | grep '/docs/FTL.TXT$') || fail "$archive holds no docs/FTL.TXT"
  [ "$(printf '%s\n' "$member" | wc -l)" -eq 1 ] || fail "$archive holds more than one docs/FTL.TXT"
  tar -xzOf "$archive" "$member" > "$out/licenses/freetype+docs+FTL.TXT"
fi

# The exact source archives of php-src and of every LGPL library, found by their locked digest.
mkdir "$out/sources"
jq -r '.artifacts | to_entries[] | select(.key == "php-src" or (.value.license | test("LGPL"))) | .key' "$out/licenses/SUMMARY.json" |
  while read -r name; do
    sha=$(jq -r --arg name "$name" '.build_lock.artifacts[] | select(.name == $name) | .sha256' "$out/stage.json")
    file=$(find "$spc/downloads" -type f -exec shasum -a 256 {} + | awk -v sha="$sha" '$1 == sha && !found { print $2; found = 1 }')
    [ -n "$file" ] || fail "no download of $name has sha256 $sha"
    cp "$file" "$out/sources/"
  done
ls -l "$out/sources"

cp -R "$overlay" "$out/provider-overlay"

(cd "$repo" && cargo xtask check-prefix "$out")

base=$(basename "$recipe" .json)
platform=${base#recipe.}
platform=${platform%-*}
name="php-prefix-$platform-$(jq -r .php_version "$recipe")"
tar -czf "$work/$name.tar.gz" -C "$out" php provider-licenses licenses sources provider-overlay stage.json ripht-recipe.json ripht-prefix.deps
(cd "$work" && shasum -a 256 "$name.tar.gz" | tee "$name.tar.gz.sha256")
[ -z "${GITHUB_ENV:-}" ] || echo "NAME=$name" >> "$GITHUB_ENV"

echo "BUILD-OK $out"
