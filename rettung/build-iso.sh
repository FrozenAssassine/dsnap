#!/bin/sh
# Build the dsnap rescue ISO from a Debian live "standard" ISO.
#
#   build-iso.sh <debian-live.iso> <static dsnap binary> <out.iso>
#
# Needs xorriso; no root. The Debian system and its signed boot chain stay as
# they are. Added are dsnap, the guided restore script, a hook that puts both
# on the running system, and one boot menu entry, made the default.
#
# The binary has to be linked statically:
#   RUSTFLAGS="-C target-feature=+crt-static" \
#     cargo build --release -p dsnap-cli --target x86_64-unknown-linux-gnu
set -eu
[ $# = 3 ] || { echo "usage: $0 <debian-live.iso> <dsnap> <out.iso>" >&2; exit 2; }
src=$1 bin=$2 out=$3
here=$(dirname "$(readlink -f "$0")")
command -v xorriso >/dev/null || { echo "xorriso is missing" >&2; exit 1; }
[ -f "$src" ] || { echo "$src is missing" >&2; exit 1; }
if ldd "$bin" 2>/dev/null | grep -q '=>'; then
    echo "$bin is linked dynamically; see the top of this script" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/dsnap"
xorriso -osirrox on -indev "$src" \
    -extract /boot/grub/grub.cfg "$work/grub.cfg" \
    -extract /isolinux/live.cfg "$work/live.cfg" \
    -extract /isolinux/isolinux.cfg "$work/isolinux.cfg" >/dev/null 2>&1
chmod u+w "$work/grub.cfg" "$work/live.cfg" "$work/isolinux.cfg"

# console=ttyS0 gives a login on a serial port where there is one; tty0 comes
# last, so messages stay on the screen.
opts='boot=live components quiet console=ttyS0,115200 console=tty0 keyboard-layouts=de live-config.hooks=file:///run/live/medium/dsnap/hook'

kernel=$(sed -n 's|^[[:space:]]*linux[[:space:]]\{1,\}\(/live/vmlinuz[^[:space:]]*\).*|\1|p' "$work/grub.cfg" | head -1)
initrd=$(sed -n 's|^[[:space:]]*initrd[[:space:]]\{1,\}\(/live/initrd[^[:space:]]*\).*|\1|p' "$work/grub.cfg" | head -1)
[ -n "$kernel" ] && [ -n "$initrd" ] || { echo "the boot menu of $src was not understood" >&2; exit 1; }
cat >"$work/entry" <<EOF
set default=0
set timeout=5
menuentry "dsnap-Rettungssystem" --hotkey=d {
	linux	$kernel $opts
	initrd	$initrd
}
EOF
# Before the first entry, so that it is number 0 in the menu.
awk -v entry="$work/entry" '
    !done && /^menuentry/ { while ((getline line < entry) > 0) print line; done = 1 }
    { print }
' "$work/grub.cfg" >"$work/grub.new"
[ "$(grep -m1 '^menuentry' "$work/grub.new" | cut -d'"' -f2)" = "dsnap-Rettungssystem" ] ||
    { echo "the dsnap entry is not the first one in grub.cfg" >&2; exit 1; }

{
    cat <<EOF
label dsnap
	menu label ^dsnap-Rettungssystem
	menu default
	linux /live/vmlinuz
	initrd /live/initrd.img
	append $opts

EOF
    sed '/menu default/d' "$work/live.cfg"
} >"$work/live.new"
sed 's/^timeout .*/timeout 50/' "$work/isolinux.cfg" >"$work/isolinux.new"

cp "$bin" "$work/dsnap/dsnap"
cp "$here/rettung.sh" "$work/dsnap/rettung.sh"
# live-config runs this on every start of the rescue system.
cat >"$work/dsnap/hook" <<'EOF'
#!/bin/sh
cp /run/live/medium/dsnap/dsnap /usr/local/bin/dsnap
cp /run/live/medium/dsnap/rettung.sh /usr/local/bin/rettung
chmod 755 /usr/local/bin/dsnap /usr/local/bin/rettung
cat >/etc/profile.d/zz-dsnap.sh <<'MOTD'
printf '\n  dsnap-Rettungssystem.  Zum Wiederherstellen eingeben:  sudo rettung\n\n'
MOTD
EOF

rm -f "$out"
xorriso -indev "$src" -outdev "$out" -boot_image any replay \
    -map "$work/grub.new" /boot/grub/grub.cfg \
    -map "$work/live.new" /isolinux/live.cfg \
    -map "$work/isolinux.new" /isolinux/isolinux.cfg \
    -map "$work/dsnap" /dsnap \
    -chmod 0755 /dsnap/dsnap /dsnap/rettung.sh /dsnap/hook -- \
    2>&1 | grep -E 'FAILURE|SORRY|Writing to|completed successfully' || true
[ -s "$out" ] || { echo "no ISO was written" >&2; exit 1; }
echo "written: $out"
