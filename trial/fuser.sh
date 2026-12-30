#!/bin/bash
export XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=GNOME LANG=C.UTF-8 WAYLAND_DISPLAY=wayland-0 DISPLAY=:0
cd ~; A=com.flectar.mail; K=$(cat fpr 2>/dev/null)
fp(){ flatpak run "${P[@]}" --filesystem=/trial:ro --filesystem=/keys:ro --command=bash $A "$@"; }
imp(){ fp /trial/ask.sh "$1" /keys/secret.asc --import; }
lst(){ fp /trial/ask.sh "$1" - --with-colons --fixed-list-mode --list-secret-keys; }
sgn(){ python3 /trial/keys.py 9 /home/trial/w-$2.png trialword & fp /trial/ask.sh "$1" - --armor --digest-algo SHA256 --local-user "$K" --detach-sign; wait; }
P=()
case $1 in
key) flatpak install --user -y --noninteractive /trial/app.flatpak 2>&1 | tail -2; flatpak info --show-permissions $A
  flatpak run --command=bash $A -c 'command -v gpg gpg-agent gpgconf pinentry; gpg --version | head -1; gpgconf --list-dirs | grep -E "homedir|agent-socket|libexec"; ls /usr/libexec/keyboxd /usr/bin/pinentry* 2>&1; ls -la ~ | head'
  mkdir -m 700 other; gpg --homedir other --batch --pinentry-mode loopback --passphrase trialword --quick-generate-key 'Trial <trial@example.org>' default default 1d 2>/dev/null
  gpg --homedir other --with-colons --list-keys | awk -F: '/^fpr/{print $10; exit}' > fpr
  gpg --homedir other --batch --pinentry-mode loopback --passphrase trialword --armor --export-secret-keys > /keys/secret.asc; gpgconf --homedir other --kill all;;
shell) systemd-run --user --unit=shell -E XDG_SESSION_TYPE=wayland -E XDG_CURRENT_DESKTOP=GNOME gnome-shell --headless --unsafe-mode --virtual-monitor 1280x800 --wayland-display wayland-0
  for i in $(seq 40); do busctl --user list --no-pager | grep -q 'SystemPrompter .*gnome-shell' && break; sleep 1; done; sleep 3;;
asis) echo "######## A. the app's sandbox as it is"
  imp "import, no folder"
  fp -c 'gpg --batch --list-keys; ls -ld ~/.gnupg; bash /trial/ask.sh import /keys/secret.asc --import; bash /trial/ask.sh sign - --armor --local-user '$K' --detach-sign; bash /trial/ask.sh make - --pinentry-mode ask --quick-generate-key new@example.org default default 1d; gpgconf --kill all'
  lst "the app started again"; echo "on the host:"; ls -ld ~/.gnupg ~/.var/app/$A/.gnupg ;;
persist) echo "######## B. only --persist=.gnupg"; P=(--persist=.gnupg)
  fp -c 'gpg --batch --list-keys; bash /trial/ask.sh import /keys/secret.asc --import'; lst "the app started again"; sgn "sign" b;;
host) echo "######## C. the host's agent and folder, $2"; P=(--socket=gpg-agent --filesystem=~/.gnupg:create)
  systemctl --user stop gpg-agent.socket keyboxd.socket gpg-agent keyboxd 2>/dev/null; gpgconf --kill all; pkill -u trial keyboxd; pkill -u trial gpg-agent; rm -rf ~/.gnupg; sleep 1
  H(){ echo "  on the host, $1:"; timeout 20 gpg --batch --list-secret-keys 2>&1 | sed 's/^/    /'; echo "    exit ${PIPESTATUS[0]}"; }
  D(){ echo "  programs: $(ps -u trial -o pid=,args= | grep -E 'gpg-agent|keyboxd' | grep -v grep | tr -s ' ' | tr '\n' ';')"; }
  case $3 in
   nothing) ;;                                             # nobody used GnuPG before
   stopped) gpg --batch --list-keys; gpgconf --kill all;;  # used before, nothing runs
   running) H before;gpg-connect-agent /bye >/dev/null;;   # used in this session
   socket) gpg --batch --list-keys; gpgconf --kill all; systemctl --user start gpg-agent.socket;;
   sockets) gpg --batch --list-keys; gpgconf --kill all; systemctl --user start gpg-agent.socket keyboxd.socket;;
  esac
  [ -n "$4" ] && P+=("$4"); D; imp import; D; lst "listed in the app"; H "after the import"; sgn sign "c$3$5"; D; H "at the end";;
cold) echo "######## D. the key is there, no agent runs on the host, the app signs first"; P=(--socket=gpg-agent --filesystem=~/.gnupg:create)
  gpgconf --kill all; pkill -u trial keyboxd; pkill -u trial gpg-agent; sleep 1; ls -l /run/user/1000/gnupg; sgn sign cold ;;
esac
