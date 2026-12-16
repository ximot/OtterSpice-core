#!/bin/sh
# Run inside the test VM as user ubuntu (X11 session) while 'record incus ... 30' runs on the host:
#   incus exec ai2:otterspice-test --user 1000 --cwd /home/ubuntu -- ./drive.sh 4
# Needs xdotool xclip xterm imagemagick pulseaudio-utils x11-utils; raw.qemu sound device on the VM.
# Harmless desktop activity for fixture recording; runs inside the test VM as user ubuntu.
export DISPLAY=:0 XAUTHORITY=/run/user/1000/gdm/Xauthority XDG_RUNTIME_DIR=/run/user/1000
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
sleep ${1:-3}
xterm -geometry 70x20+100+100 -e sh -c 'while :; do date; sleep 0.3; done' >/dev/null 2>&1 </dev/null  &
xterm -geometry 60x18+500+300 -bg navy -fg white >/dev/null 2>&1 </dev/null  &
display -geometry +50+50 /home/ubuntu/plasma.png >/dev/null 2>&1 </dev/null &
sleep 2
W3=$(xdotool search --name plasma | head -1)
W1=$(xdotool search --class xterm | head -1)
W2=$(xdotool search --class xterm | tail -1)
(timeout 3 paplay /usr/share/sounds/freedesktop/stereo/phone-incoming-call.oga || timeout 3 speaker-test -t sine -f 440 -l 1) >/dev/null 2>&1 &
for i in 1 2 3 4 5 6; do
  xdotool windowmove $W1 $((100+i*60)) $((100+i*25))
  xdotool windowsize $W2 $((400+i*40)) $((250+i*20))
  xdotool windowmove $W3 $((50+i*70)) $((50+i*30))
  sleep 0.25
done
xdotool windowfocus $W2
xdotool type --delay 40 "echo zazolc gesla jazn; ls /usr/share"
xdotool key Return
printf 'zażółć gęślą jaźń' | setsid xclip -selection clipboard >/dev/null 2>&1
printf 'primary sel' | setsid xclip -selection primary >/dev/null 2>&1
sleep 1
# shape changes: I-beam over xterm, arrow on root, resize arrows on a border
xdotool mousemove --window $W2 100 80; sleep 0.4
xdotool mousemove 1200 700; sleep 0.4
xdotool mousemove --window $W2 1 100; sleep 0.4
xdotool mousemove --window $W2 100 80; sleep 0.4
for i in 1 2 3 4 5 6 7 8; do
  xdotool mousemove $((200+i*80)) $((150+i*30))
  sleep 0.1
done
xdotool mousemove 900 500 click 1
sleep 1
xdotool windowmove $W2 300 400
xdotool key ctrl+l
xdotool type --delay 30 "clear; cat /etc/os-release"
xdotool key Return
sleep 1
for z in 48 32 24; do
  gsettings set org.gnome.desktop.interface cursor-size $z
  xdotool mousemove --window $W2 100 80; sleep 0.4
  xdotool mousemove 1200 700; sleep 0.4
done
xrandr --output Virtual-1 --mode 1920x1200; sleep 3
xrandr --output Virtual-1 --mode 1280x800; sleep 3
pkill xterm; pkill display
