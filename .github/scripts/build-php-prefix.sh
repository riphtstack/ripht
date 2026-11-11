#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: build-php-prefix.sh --recipe FILE --spc DIR --work DIR --out DIR

Builds the static PHP prefix a recipe describes, linked against the system
iconv, and packages it with its build lock, license notices, LGPL sources and
the static-php-cli overlay it was built with.

  --recipe FILE  runtime recipe: .github/php-prefix/recipe.<platform>-<branch>.json
  --spc DIR      static-php-cli checkout at the commit .github/php-prefix/spc-sha pins
  --work DIR     scratch directory: source overrides, staging, and the packaged
                 php-prefix-<platform>-<php version>.tar.gz with its .sha256
  --out DIR      artifact directory to create: php/, licenses/, sources/,
                 provider-overlay/, stage.json

Prints "BUILD-OK <out>" once the artifact is packaged.
EOF
}

fail() {
  echo "build-php-prefix: $*" >&2
  exit 1
}

recipe='' spc='' work='' out=''
while [ $# -gt 0 ]; do
  case $1 in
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

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
overlay=$repo/.github/php-prefix/spc-overlay
recipe=$(cd "$(dirname "$recipe")" && pwd)/$(basename "$recipe")
spc=$(cd "$spc" && pwd)
mkdir -p "$work" "$(dirname "$out")"
work=$(cd "$work" && pwd)
out=$(cd "$(dirname "$out")" && pwd)/$(basename "$out")
os=$(uname -s)

pinned=$(cat "$repo/.github/php-prefix/spc-sha")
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
source_args=()
while read -r name location; do
  [ -f "$work/sources/$name.archive" ] || curl -fsSL --retry 3 -o "$work/sources/$name.archive" "$location"
  source_args+=(--source "$name=$work/sources/$name.archive")
done < <(jq -r '.source_overrides | to_entries[] | "\(.key) \(.value.location)"' "$recipe")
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
for package in ext-iconv libxml2 xz postgresql; do
  (cd "$spc" && php bin/spc dev:info "$package" --json --no-interaction) |
    jq -e '.registry == "ripht-system-iconv" and ([.package | to_entries[] | select(.key | test("^depends(@(unix|linux|macos))?$")) | .value[]] | index("libiconv") == null)' > /dev/null ||
    fail "static-php-cli does not take $package from the overlay"
done
jq -e '.package["php-extension"]["arg-type@unix"] == "with"' <(cd "$spc" && php bin/spc dev:info ext-iconv --json --no-interaction) > /dev/null ||
  fail "static-php-cli does not configure ext-iconv --with-iconv"
(cd "$spc" && php bin/spc dev:dump-stages libxml2 "$work/stages.json" --no-interaction > /dev/null)
jq -e '.libxml2.stages.build.class == "Ripht\\SpcOverlay\\libxml2"' "$work/stages.json" > /dev/null ||
  fail "static-php-cli does not build libxml2 with the overlay class"

(cd "$spc" && php bin/spc craft craft.yml --no-interaction)

for leftover in lib/libiconv.a lib/libcharset.a include/iconv.h; do
  [ ! -e "$spc/buildroot/$leftover" ] || fail "the build installed GNU libiconv: buildroot/$leftover"
done

version=$(jq -r '."spc-version"' "$spc/buildroot/build-manifest.json")
source_sha256=$(git -C "$spc" archive --format=tar HEAD | shasum -a 256 | cut -d' ' -f1)
if [ "$os" = Darwin ]; then
  platform_args=(--compiler "$(xcrun -f clang)" --sdk "$(xcrun --show-sdk-path)")
else
  # The platform identity refuses a symlinked compiler; static-php-cli builds with gcc.
  platform_args=(--compiler "$(readlink -f "$(command -v gcc)")")
fi
mkdir "$out"
"$ripht_prefix" stage --recipe "$recipe" --workspace "$spc" \
  --provider-version "$version" --provider-source-commit "$head" \
  --provider-source-sha256 "$source_sha256" \
  "${platform_args[@]}" --out "$out/php" > "$out/stage.json"
cat "$out/stage.json"

artifacts=$(jq -r '[.build_lock.artifacts[].name] | join(",")' "$out/stage.json")
(cd "$spc" && php bin/spc dump-license "$artifacts" --no-interaction --dump-dir "$out/licenses")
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
tar -czf "$work/$name.tar.gz" -C "$out" php licenses sources provider-overlay stage.json
(cd "$work" && shasum -a 256 "$name.tar.gz" | tee "$name.tar.gz.sha256")
[ -z "${GITHUB_ENV:-}" ] || echo "NAME=$name" >> "$GITHUB_ENV"

echo "BUILD-OK $out"
