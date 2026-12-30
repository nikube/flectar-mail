#!/bin/bash
useradd -m trial; mkdir -m 777 /keys; loginctl enable-linger trial; for i in $(seq 20); do [ -S /run/user/1000/bus ] && break; sleep 1; done
runuser -u trial -- flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
u(){ runuser -u trial -- bash /trial/fuser.sh "$@" 2>&1; }
flatpak --version; u key; u shell; u host "used in this session" running; u cold
mkdir -p /trial/out; cp /home/trial/w-*.png /trial/out/; ls -l /trial/out
