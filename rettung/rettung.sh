#!/bin/bash
# dsnap-Rettungssystem: gefuehrtes Zurueckschreiben eines Abbilds.
#
# Aus dem Abbild einer ganzen Platte kommt wahlweise alles, eine einzelne
# Partition oder nur die Partitionstabelle zurueck.
#
# Schreibt erst nach einer ausgeschriebenen Bestaetigung, und nur auf das dort
# genannte Geraet. Laufwerke mit Abbildern werden nur lesend eingehaengt. Das
# Rettungsmedium selbst steht nie zur Wahl, und was das Abbild traegt, auch
# nicht (bei ganzen Platten die Platte, bei einer Partition die Partition).

export LC_ALL=C.UTF-8
MEDIUM=/run/live/medium
MNT=/mnt/dsnap
PW=''

say()   { printf '%s\n' "$*"; }
step()  { printf '\n=== %s ===\n' "$*"; }
die()   { say; say "Abbruch: $*"; exit 1; }
ask()   { local a; IFS= read -r -p "$1" a || die "keine Eingabe"; REPLY=$a; }
human() { numfmt --to=iec-i --suffix=B "$1"; }

[ "$(id -u)" = 0 ] || exec sudo "$0" "$@"
command -v dsnap >/dev/null || die "dsnap fehlt auf diesem System"

# Die ganze Platte, auf der ein Geraet liegt, als /dev/...
disk_of() {
    local dev parent
    dev=$(readlink -f "$1")
    parent=$(lsblk -dno PKNAME "$dev" 2>/dev/null)
    if [ -n "$parent" ]; then echo "/dev/$parent"; else echo "$dev"; fi
}

# dsnap aufrufen; das Kennwort geht ueber die Standardeingabe, nie in die
# Befehlszeile.
run() {
    if [ -n "$PW" ]; then printf '%s' "$PW" | dsnap "$@" --password-stdin
    else dsnap "$@"
    fi
}

describe() {
    local d=$1
    printf '%s  %s  Modell: %s  Seriennummer: %s  Anschluss: %s\n' \
        "$d" "$(human "$(blockdev --getsize64 "$d")")" \
        "$(lsblk -dno MODEL "$d" | xargs)" \
        "$(lsblk -dno SERIAL "$d" | xargs)" \
        "$(lsblk -dno TRAN "$d" | xargs)"
    lsblk -ino NAME,SIZE,FSTYPE,LABEL "$d" | sed 's/^/      /'
}

BOOT=''
src=$(findmnt -no SOURCE "$MEDIUM" 2>/dev/null)
[ -n "$src" ] && BOOT=$(disk_of "$src")

# --- 1. Abbilder suchen -------------------------------------------------
step "1. Abbilder suchen"
# Was das System von sich aus eingeschaltet hat, loslassen.
swapoff -a 2>/dev/null
IMAGES=()
mkdir -p "$MNT"
while read -r dev fstype; do
    type=$fstype
    case "$fstype" in
        # Debians Kern kennt den NTFS-Treiber nur unter diesem Namen.
        ntfs)        opts=ro type=ntfs3 ;;
        vfat|exfat)  opts=ro ;;
        ext3|ext4)   opts=ro,noload ;;
        ext2)        opts=ro ;;
        xfs)         opts=ro,norecovery,nouuid ;;
        btrfs)       opts=ro,rescue=nologreplay ;;
        BitLocker)
            say "  $dev ist mit BitLocker verschluesselt und kann hier nicht gelesen werden."
            continue ;;
        *) continue ;;
    esac
    [ "$(disk_of "$dev")" = "$BOOT" ] && continue
    at="$MNT/$(basename "$dev")"
    mkdir -p "$at"
    if ! mountpoint -q "$at"; then
        err=$(mount -t "$type" -o "$opts" "$dev" "$at" 2>&1) || { say "  $dev ($fstype) laesst sich nicht einhaengen: $err"; continue; }
    fi
    found=0
    while IFS= read -r -d '' f; do
        IMAGES+=("$f")
        found=1
    done < <(find "$at" -maxdepth 5 -type f -iname '*.dsna' \
        -not -path '*/$RECYCLE.BIN/*' -not -path '*/System Volume Information/*' -print0 2>/dev/null | sort -z)
    [ "$found" = 1 ] || umount "$at" 2>/dev/null
done < <(lsblk -rpno NAME,FSTYPE | awk 'NF == 2')

[ "${#IMAGES[@]}" -gt 0 ] || die "kein Abbild (*.dsna) gefunden. Ist die Platte mit den Abbildern angeschlossen?"
for i in "${!IMAGES[@]}"; do
    f=${IMAGES[$i]}
    bytes=$(du -cb -- "$f" "$f".[0-9][0-9][0-9] 2>/dev/null | tail -1 | cut -f1)
    printf '  %2d)  %s  (%s, %s)\n' $((i + 1)) "${f#"$MNT"/}" \
        "$(human "$bytes")" "$(date -r "$f" '+%d.%m.%Y %H:%M')"
done
pick_image() { # <Frage>; Ergebnis in PICKED
    while :; do
        ask "$1"
        [ "$REPLY" = q ] && die "auf Wunsch beendet"
        case "$REPLY" in ''|*[!0-9]*) say "Bitte eine Nummer (q beendet)."; continue ;; esac
        if [ "$REPLY" -ge 1 ] && [ "$REPLY" -le "${#IMAGES[@]}" ]; then
            PICKED=${IMAGES[$((REPLY - 1))]}
            return
        fi
        say "Diese Nummer gibt es nicht."
    done
}
pick_image "Welches Abbild? "
IMAGE=$PICKED

# --- 2. Abbild lesen ----------------------------------------------------
step "2. Abbild lesen und pruefen"
info=$(run --json info "$IMAGE" 2>&1)
status=$?
if [ $status != 0 ] && grep -q 'encrypted' <<<"$info"; then
    IFS= read -r -s -p "Kennwort des Abbilds: " PW || die "keine Eingabe"
    say
    info=$(run --json info "$IMAGE" 2>&1)
    status=$?
fi
[ $status = 0 ] || die "das Abbild laesst sich nicht lesen: $info"
SIZE=$(grep -oP '"source_size":\s*\K[0-9]+' <<<"$info" | head -1)
FS=$(grep -oP '"filesystem":\s*"\K[^"]*' <<<"$info" | head -1)
[ -n "$SIZE" ] || die "das Abbild nennt keine Groesse"
say "  Inhalt: ${FS:-unbekannt}, $(human "$SIZE")"

PARENT=()
if grep -qP '"parent":\s*\{' <<<"$info"; then
    say "  Das ist eine Differenzsicherung. Dazu gehoert die Sicherung, auf der sie aufbaut;"
    say "  baut auch die auf einer auf, muss jene im selben Ordner liegen."
    pick_image "Auf welcher Sicherung baut sie auf? "
    PARENT=(--parent "$PICKED")
fi

say "  Das Abbild wird vollstaendig geprueft, bevor irgendetwas geschrieben wird."
run verify "$IMAGE" "${PARENT[@]}" || die "die Pruefung ist fehlgeschlagen; nichts wurde geschrieben"

# --- 3. Ziel waehlen ----------------------------------------------------
step "3. Ziel waehlen"
# Wo die Abbilder liegen: die ganze Platte scheidet als Ziel aus, und beim
# Zurueckschreiben eines einzelnen Volumes nur dessen Partition (Abbild von C:
# auf D: derselben Platte ist der uebliche Fall).
keep_disks=() keep_parts=()
for f in "$IMAGE" "${PARENT[1]:-}"; do
    [ -n "$f" ] || continue
    src=$(readlink -f "$(findmnt -no SOURCE -T "$f")")
    keep_parts+=("$src")
    keep_disks+=("$(disk_of "$src")")
done
# Die uebrigen Laufwerke mit Abbildern loslassen: sie koennten das Ziel sein.
for at in "$MNT"/*; do
    mountpoint -q "$at" || continue
    used=0
    for f in "$IMAGE" "${PARENT[1]:-}"; do [[ $f == "$at"/* ]] && used=1; done
    [ $used = 1 ] || umount "$at"
done
command -v vgchange >/dev/null && vgchange -an >/dev/null 2>&1

# Was zurueckkommt (SCOPE: all, part oder table) und wie viel das Ziel dafuer
# mindestens fassen muss (NEED).
SCOPE=all
PART=''
NEED=$SIZE
NUMBERS=() NEEDS=()
case "$FS" in
    *" disk"*) image=disk ;;
    *)         image=volume ;;
esac
# Die Partitionen des Abbilds. Gelingt das nicht (keine lesbare Tabelle), geht
# nur die ganze Platte, und nur auf eine mindestens gleich grosse.
if [ $image = disk ] && layout=$(run --json list-image "$IMAGE" "${PARENT[@]}" 2>/dev/null); then
    mapfile -t NUMBERS < <(grep -oP '"number":\s*\K[0-9]+' <<<"$layout")
    mapfile -t lens < <(grep -oP '"len":\s*\K[0-9]+' <<<"$layout")
    mapfile -t fs_sizes < <(grep -oP '"fs_size":\s*\K(null|[0-9]+)' <<<"$layout")
    # Eine Partition braucht, was ihr Dateisystem belegt; ist das unbekannt,
    # ihre ganze Laenge.
    for i in "${!NUMBERS[@]}"; do
        need=${fs_sizes[$i]}
        [ "$need" = null ] && need=${lens[$i]}
        NEEDS+=("$need")
    done
fi
if [ "${#NUMBERS[@]}" -gt 0 ]; then
    say
    run list-image "$IMAGE" "${PARENT[@]}" | sed 's/^/  /'
    say
    say "   1)  die ganze Platte"
    say "   2)  eine einzelne Partition"
    say "   3)  nur die Partitionstabelle (die Inhalte auf dem Ziel bleiben)"
    while :; do
        ask "Was zurueckschreiben? "
        case "$REPLY" in
            q) die "auf Wunsch beendet" ;;
            1) break ;;
            2) SCOPE=part; break ;;
            3) SCOPE=table; NEED=1; break ;;
            *) say "Bitte 1, 2 oder 3 (q beendet)." ;;
        esac
    done
fi
while [ $SCOPE = part ] && [ -z "$PART" ]; do
    ask "Welche Partition (Nummer in der Spalte NR)? "
    [ "$REPLY" = q ] && die "auf Wunsch beendet"
    for i in "${!NUMBERS[@]}"; do
        if [ "$REPLY" = "${NUMBERS[$i]}" ]; then PART=$REPLY NEED=${NEEDS[$i]}; fi
    done
    [ -n "$PART" ] || say "Diese Partition gibt es nicht."
done

# Auf eine kleinere Platte geht das Abbild einer ganzen Platte nur, wenn
# wenigstens die Dateisysteme zusammen darauf passen.
LEAST=$NEED
if [ $image = disk ] && [ $SCOPE = all ] && [ "${#NEEDS[@]}" -gt 0 ]; then
    LEAST=0
    for need in "${NEEDS[@]}"; do LEAST=$((LEAST + need)); done
fi

if [ $SCOPE = part ]; then
    kind=part; say "  Eine einzelne Partition: Ziel ist eine Partition."
elif [ $image = disk ]; then
    kind=disk; say "  Abbild einer ganzen Platte: Ziel ist eine ganze Platte."
else
    kind=part; say "  Abbild eines einzelnen Volumes: Ziel ist eine Partition."
fi

TARGETS=()
while read -r dev type; do
    [ "$type" = "$kind" ] || continue
    d=$(disk_of "$dev")
    [ "$d" = "$BOOT" ] && continue
    skip=0
    if [ "$kind" = disk ]; then
        for k in "${keep_disks[@]}"; do [ "$d" = "$k" ] && skip=1; done
    else
        for k in "${keep_parts[@]}"; do [ "$dev" = "$k" ] && skip=1; done
    fi
    [ $skip = 1 ] && continue
    have=$(blockdev --getsize64 "$dev" 2>/dev/null) || continue
    [ "$have" -gt 0 ] || continue
    if [ "$have" -lt "$LEAST" ]; then
        say "  (zu klein: $dev, $(human "$have"))"
        continue
    fi
    TARGETS+=("$dev")
done < <(lsblk -rpno NAME,TYPE)

[ "${#TARGETS[@]}" -gt 0 ] || die "kein passendes Ziel. Das Rettungsmedium und der Speicherort des Abbilds scheiden aus."
for i in "${!TARGETS[@]}"; do
    say
    printf '  %2d)  ' $((i + 1))
    if [ "$kind" = disk ]; then
        describe "${TARGETS[$i]}"
    else
        printf '%s  auf:\n      ' "${TARGETS[$i]}"
        describe "$(disk_of "${TARGETS[$i]}")"
    fi
    if [ "$kind" = disk ] && [ $SCOPE = all ] && [ "$(blockdev --getsize64 "${TARGETS[$i]}")" -lt "$SIZE" ]; then
        say "      Kleiner als das Original: die Partitionen werden angepasst, wenn die Daten passen."
    fi
done
while :; do
    ask $'\nWohin zurueckschreiben? '
    [ "$REPLY" = q ] && die "auf Wunsch beendet"
    case "$REPLY" in ''|*[!0-9]*) say "Bitte eine Nummer (q beendet)."; continue ;; esac
    if [ "$REPLY" -ge 1 ] && [ "$REPLY" -le "${#TARGETS[@]}" ]; then
        TARGET=${TARGETS[$((REPLY - 1))]}
        break
    fi
    say "Diese Nummer gibt es nicht."
done

# --- 4. Bestaetigen und schreiben ---------------------------------------
step "4. Bestaetigen"
say "  Abbild: ${IMAGE#"$MNT"/}"
say "  Ziel:"
describe "$(disk_of "$TARGET")" | sed 's/^/    /'
name=${TARGET#/dev/}
EXTRA=()
case $SCOPE in
    part)  EXTRA=(--partition "$PART") ;;
    table) EXTRA=(--table-only) ;;
    all)
        if [ $image = disk ] && [ "$(blockdev --getsize64 "$TARGET")" -lt "$SIZE" ]; then
            EXTRA=(--fit)
        fi ;;
esac
say
case $SCOPE in
    part)  say "  Aus dem Abbild kommt nur Partition $PART." ;;
    table) say "  Geschrieben wird nur die Partitionstabelle. Passt sie nicht zu dem, was auf"
           say "  der Platte liegt, sind die Daten danach nicht mehr erreichbar." ;;
esac
if [ $SCOPE = table ]; then
    say "  Die Partitionstabelle auf $TARGET wird ueberschrieben. Das laesst sich nicht rueckgaengig machen."
else
    say "  ALLES auf $TARGET wird ueberschrieben. Das laesst sich nicht rueckgaengig machen."
fi
ask "  Zum Fortfahren genau eingeben:  LOESCHEN $name : "
[ "$REPLY" = "LOESCHEN $name" ] || die "nicht bestaetigt; nichts wurde geschrieben"

step "5. Zurueckschreiben"
run restore "$IMAGE" "$TARGET" "${PARENT[@]}" "${EXTRA[@]}" --yes-overwrite-device ||
    die "das Zurueckschreiben ist fehlgeschlagen (Meldung oben). Hat dsnap die Anfrage schon
vorab abgelehnt, etwa weil die Partitionen nicht passen, wurde nichts geschrieben;
sonst ist das Ziel jetzt unvollstaendig."
sync
if [ "$kind" = disk ] && ! err=$(blockdev --rereadpt "$TARGET" 2>&1); then
    say "  Der Kern hat die neue Partitionstabelle nicht uebernommen ($err)."
    say "  Geschrieben ist alles; nach dem Neustart ist sie da."
fi

step "Fertig"
describe "$(disk_of "$TARGET")" | sed 's/^/  /'
for at in "$MNT"/*; do mountpoint -q "$at" && umount "$at"; done
say
say "Jetzt 'sudo poweroff' eingeben, das Rettungsmedium abziehen und neu starten."
