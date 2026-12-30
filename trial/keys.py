"""Types a word and Return into the headless GNOME session, after a picture."""
import sys, time
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
def call(name, path, iface, method, args=None):
    return bus.call_sync(name, path, iface, method, args, None, 0, 5000, None)
time.sleep(int(sys.argv[1]))
try:
    print('picture', call('org.gnome.Shell.Screenshot', '/org/gnome/Shell/Screenshot', 'org.gnome.Shell.Screenshot',
        'Screenshot', GLib.Variant('(bbs)', (False, False, sys.argv[2]))).unpack())
except GLib.Error as e: print('no picture', e.message)
D = 'org.gnome.Mutter.RemoteDesktop'
try:
    s = call(D, '/org/gnome/Mutter/RemoteDesktop', D, 'CreateSession').unpack()[0]
    call(D, s, D + '.Session', 'Start')
    for word in sys.argv[3].split(','):
        for k in [0xff1b] if word == 'ESC' else [ord(c) for c in word] + [0xff0d]:
            for down in (True, False):
                call(D, s, D + '.Session', 'NotifyKeyboardKeysym', GLib.Variant('(ub)', (k, down))); time.sleep(0.03)
        time.sleep(2.5)
    print('typed')
except GLib.Error as e: print('not typed', e.message)
