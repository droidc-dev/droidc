#!/bin/sh
# Inside the image of the Containerfile beside this: puts the portal frontend and the permission store in the
# directory $1, with the loader and the libraries they need, their licences, and where their sources are.
set -eu
out=$1

# Ubuntu keeps its archive as it was at any time. The image's own time is when its packages were last changed.
day=$(date -u -d "@$(stat -c %Y /var/lib/dpkg/status)" +%Y%m%dT%H%M%SZ)
if [ -s /run/secrets/ca ]; then
  echo 'Acquire::https::CAInfo "/run/secrets/ca";' >/etc/apt/apt.conf.d/99ca
  sed -i 's|http://|https://|' /etc/apt/sources.list.d/*
fi
export DEBIAN_FRONTEND=noninteractive
# That archive is only on https, and the image knows no certificates. These don't end up in the bundle.
apt-get update
apt-get install -y --no-install-recommends ca-certificates
apt-get --snapshot "$day" update
apt-get --snapshot "$day" install -y --no-install-recommends xdg-desktop-portal

mkdir -p "$out/bin" "$out/lib" "$out/licenses"
for program in xdg-desktop-portal xdg-permission-store; do
  cp "/usr/libexec/$program" "$out/bin/"
done
ldd "$out"/bin/* | sed -n 's/.* => \(\/[^ ]*\) .*/\1/p; s/^[[:space:]]*\(\/[^ ]*ld-linux[^ ]*\) .*/\1/p' | sort -u >/libs
while read -r lib; do cp -L "$lib" "$out/lib/"; done </libs
# The program that starts the others, whatever the image's own C library is.
mv "$out"/lib/ld-linux-* "$out/ld.so"

# Whose files these are. Ubuntu has /usr/lib as /lib too, and a library's real name is the package's.
while read -r lib; do readlink -f "$lib"; done </libs >/files
# shellcheck disable=SC2046 # one path a line
dpkg-query -S $(cat /files) /usr/libexec/xdg-desktop-portal | cut -d: -f1 | sort -u >/packages
{
  echo "Built from Ubuntu's packages as of $day. Their sources, by name and version:"
  # shellcheck disable=SC2046 # one name a line
  dpkg-query -W -f '${source:Package} ${source:Version}\n' $(cat /packages) | sort -u | while read -r name version; do
    echo "$name $version https://launchpad.net/ubuntu/+source/$name/$version"
  done
} >"$out/SOURCES"
while read -r package; do cp -L "/usr/share/doc/$package/copyright" "$out/licenses/$package"; done </packages
"$out/ld.so" --library-path "$out/lib" "$out/bin/xdg-desktop-portal" --version >"$out/VERSION"
