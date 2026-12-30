#!/bin/bash
# In a fresh container: put a desktop on it, then see what each package brings.
D=$1; . /etc/os-release; export DEBIAN_FRONTEND=noninteractive
echo "######## $PRETTY_NAME, desktop: $D"
case "$ID" in fedora|almalinux) F=rh;; opensuse*) F=su;; *) F=de;; esac
case $F in
 rh) in_(){ dnf -y install "$@"; }; dry(){ dnf --assumeno install "$@"; }; ls_(){ rpm -qa --qf '%{name}\n' | sort -u; }
     [ $ID = almalinux ] && { in_ epel-release; dnf -y install dnf-plugins-core; dnf config-manager --set-enabled crb; } >/dev/null 2>&1
     G=gnome-shell; K=plasma-workspace; X="xorg-x11-server-Xvfb dbus-daemon";;
 su) zypper -nq ref >/dev/null; in_(){ zypper -n --no-gpg-checks in --recommends --allow-unsigned-rpm "$@"; r=$?; [ $r -ge 100 ] && r=0; return $r; }; dry(){ zypper -n --no-gpg-checks in --recommends --allow-unsigned-rpm --dry-run --details "$@"; }; ls_(){ rpm -qa --qf '%{name}\n' | sort -u; }
     has(){ zypper -nq se -x "$1" >/dev/null; }
     G=gnome-shell; for p in patterns-gnome-gnome_basic patterns-gnome-gnome; do has $p && { G=$p; break; }; done
     K=plasma6-workspace; for p in patterns-kde-kde_plasma patterns-kde-kde; do has $p && { K=$p; break; }; done; echo "with $G or $K"; : $(zypper -nq se -x plasma6-workspace >/dev/null && echo plasma6-workspace || echo plasma5-workspace); X="xorg-x11-server-Xvfb dbus-1-daemon";;
 de) apt-get -qq update; in_(){ apt-get -y install "$@"; }; dry(){ apt-get -s install "$@"; }; ls_(){ dpkg-query -Wf '${Package}\n' | sort -u; }
     G=gnome-shell; K=plasma-workspace; X="xvfb dbus";;
esac
E_=rpm; [ $F = de ] && E_=deb
case $D in gnome) in_ $G;; kde) in_ $K;; esac > /tmp/desk 2>&1 || { echo "DESKTOP FAILED"; tail -5 /tmp/desk; }
pe(){ ls_ | grep -E '^pinentry' | tr '\n' ' '; echo; }
df -h / | tail -1; echo "before: $(pe)"; ls_ > /tmp/a; dry /out/old.$E_ > /tmp/old 2>&1
echo "old would bring: $(grep -oE 'pinentry[a-z0-9-]*' /tmp/old | sort -u | tr '\n' ' ')"
in_ /out/new.$E_ > /tmp/new 2>&1 || { echo "INSTALL FAILED"; tail -15 /tmp/new; }
ls_ > /tmp/b; echo "after new: $(pe)"
echo "new packages: $(comm -13 /tmp/a /tmp/b | wc -l): $(comm -13 /tmp/a /tmp/b | tr '\n' ' ')"
# Which pinentry gpg-agent gets, and whether it can show a window. Needs no key.
in_ $X > /tmp/x 2>&1
Xvfb :7 -screen 0 1024x768x24 >/dev/null 2>&1 & sleep 1; export DISPLAY=:7
[ $D = kde ] && export KDE_FULL_SESSION=true XDG_CURRENT_DESKTOP=KDE
echo "pinentry is: $(readlink -f /usr/bin/pinentry) says: $(printf 'GETINFO flavor\nBYE\n' | timeout 40 dbus-run-session -- /usr/bin/pinentry --display :7 2>&1 | grep -v '^OK' | tr '\n' ' ')"
