#!/bin/sh
# Makes /repo from /platform and app.py, inside the image build.
set -eu
arch=$(flatpak --default-arch)
platform=org.droidc.Platform/$arch/1
printf '[Runtime]\nname=org.droidc.Platform\nruntime=%s\nsdk=%s\n' "$platform" "$platform" >/platform/metadata
ostree init --repo=/repo --mode=archive-z2
flatpak build-export --runtime --files=files /repo /platform 1
for app in org.droidc.One org.droidc.Two; do
  mkdir -p "/$app/files/bin" "/$app/export"
  install -m 755 /ctx/app.py "/$app/files/bin/app"
  printf '[Application]\nname=%s\nruntime=%s\nsdk=%s\ncommand=app\n' "$app" "$platform" "$platform" >"/$app/metadata"
  flatpak build-export --disable-sandbox /repo "/$app" master
  rm -r "/${app:?}"
done
install -d /usr/share/xdg-desktop-portal/portals
printf '[portal]\nDBusName=org.freedesktop.impl.portal.desktop.test\nInterfaces=org.freedesktop.impl.portal.Notification\n' \
  >/usr/share/xdg-desktop-portal/portals/test.portal
printf '[preferred]\ndefault=test\n' >/usr/share/xdg-desktop-portal/portals.conf
