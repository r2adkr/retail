"""Runs the app in an emulator against a real retaild on this computer.

usage: sudo -v; python3 test.py APK DIR-WITH-retaild-AND-retail OUT-DIR

Changes this computer's network (it hosts a retail network), so only for a
throwaway machine. An emulator or phone must be the only one `adb` sees.
"""

import hashlib
import http.client
import json
import os
import re
import socket
import subprocess
import sys
import time
import xml.etree.ElementTree as ET

APP = "dev.retail"
# retail-proto's FILE_PORT
FILE_PORT = 41618
apk, programs, out = sys.argv[1:4]
os.makedirs(out, exist_ok=True)
retail = os.path.join(programs, "retail")
shots = 0


def run(*args, check=True, timeout=120):
    r = subprocess.run(args, capture_output=True, text=True, timeout=timeout)
    if check and r.returncode:
        raise AssertionError(f"{args[:6]}: {r.stdout} {r.stderr}")
    return r.stdout.strip()


def adb(*args, **more):
    return run("adb", *args, **more)


def shell(command, **more):
    return adb("shell", command, **more)


def until(what, f, seconds=60):
    end = time.time() + seconds
    last = None
    while time.time() < end:
        try:
            last = f()
            if last:
                return last
        except (AssertionError, OSError, ValueError, subprocess.TimeoutExpired) as e:
            last = e
        time.sleep(1)
    raise AssertionError(f"not in {seconds} s: {what} (last: {last!r})")


def cpu():
    """Seconds of processor time the app has used since it started"""
    line = shell(f"top -b -n 1 -p $(pidof {APP}) | grep {APP}", check=False)
    used = re.search(r"(\d+):(\d+\.\d+)", line)
    return int(used.group(1)) * 60 + float(used.group(2)) if used else 0.0


def step(name):
    print(f"    (the app used {cpu():.1f} s)\n--- {name}", flush=True)


# The screen


def shot(name):
    global shots
    shots += 1
    with open(f"{out}/{shots:02}-{name}.png", "wb") as f:
        subprocess.run(["adb", "exec-out", "screencap", "-p"], stdout=f, timeout=60)


def nodes():
    # It fails while the screen keeps changing: never take an older one
    shell("rm -f /sdcard/ui.xml; uiautomator dump /sdcard/ui.xml", timeout=30)
    found = list(ET.fromstring(shell("cat /sdcard/ui.xml")).iter("node"))
    said = [n.get("text") for n in found]
    # A slow emulator's own programs: over the app until answered
    if any("t responding" in s and "retail" not in s for s in said) and "Wait" in said:
        press(found[said.index("Wait")])
        raise AssertionError("the emulator was too slow")
    return found


def press(n):
    x1, y1, x2, y2 = map(int, re.findall(r"\d+", n.get("bounds")))
    shell(f"input tap {(x1 + x2) // 2} {(y1 + y2) // 2}")


def texts():
    return [n.get("text") for n in nodes() if n.get("text")]


def find(pattern):
    for n in nodes():
        for said in (n.get("text"), n.get("content-desc")):
            if said and re.search(pattern, said):
                return n.attrib
    return None


def see(pattern, seconds=40):
    return until(f"{pattern!r} on the screen", lambda: find(pattern), seconds)


def tap(pattern, seconds=40):
    press(see(pattern, seconds))


def scroll_tap(pattern):
    for _ in range(6):
        if find(pattern):
            return tap(pattern)
        shell("input swipe 500 1500 500 700 300")
        time.sleep(1)
    raise AssertionError(f"{pattern!r} is not on the screen: {texts()}")


def open_app():
    shell(f"am start -W -n {APP}/.MainActivity")


# This computer


def api(method, path, raw=False):
    c = http.client.HTTPConnection("127.0.0.1", 41112, timeout=60)
    headers = {"X-Retail-Local": "1"}
    if method != "GET":
        headers["X-Retail-Token"] = run("sudo", "cat", TOKEN)
    c.request(method, path, headers=headers)
    r = c.getresponse()
    data = r.read()
    if r.status != 200:
        raise AssertionError(f"{path}: {r.status} {data[:200]}")
    return data if raw else json.loads(data)


TOKEN = os.environ.get("RETAIL_API_TOKEN_FILE", "/run/retail/api-token")


def phone_online():
    return next((p for p in api("GET", "/status")["peers"] if p["online"]), None)


def ping_phone(ip):
    return run("ping", "-c", "3", "-W", "3", ip)


def both_ways(me, ip, seconds=60):
    until("this computer reaches the phone", lambda: ping_phone(ip), seconds)
    until("the phone reaches this computer", lambda: shell(f"ping -c 3 -W 3 {me}"), seconds)


def website():
    """Whether a website answers a program on the phone"""
    said = shell(
        "(printf 'HEAD / HTTP/1.0\\r\\n\\r\\n'; sleep 3) | nc -w 8 1.1.1.1 80 2>&1", check=False
    )
    if "HTTP/1." not in said:
        raise AssertionError(f"said {said!r}")
    return True


def way_out():
    """The interface a program on the phone, not the app, gets to the internet
    by"""
    said = shell("ip route get 1.1.1.1 uid 2000 2>&1", check=False)
    found = re.search(r" dev (\S+)", said)
    return found and found.group(1)


def leave_wifi():
    """Whether the phone has a network left with Wi-Fi off. The emulator's
    mobile one sometimes does not come up."""
    before = way_out()
    shell("svc wifi disable")
    for _ in range(3):
        end = time.time() + 20
        while time.time() < end:
            now = way_out()
            if now and now != before:
                print(f"from {before} to {now}")
                return True
            time.sleep(1)
        print(f"from {before} to {way_out()}: turning mobile data off and on")
        shell("svc data disable; sleep 2; svc data enable", check=False)
    return way_out() is not None


def main():
    step("a network on this computer")
    log = open(f"{out}/retaild.log", "w")
    subprocess.Popen(
        ["sudo", os.path.join(programs, "retaild"), "--state-dir", "/var/lib/retail-test"],
        stdout=log,
        stderr=log,
    )
    until("retaild answers", lambda: api("GET", "/status"))
    said = run("sudo", retail, "server", "start", "--port", "18443", timeout=300)
    print(re.sub(r"retail1\S+", "(code)", said))
    me = until("this computer joined", lambda: api("GET", "/status")["self_node"])["ip"]
    made = run("sudo", retail, "server", "invite", "--group", "mine", "--yes")
    invite = re.search(r"retail1\S+", made).group(0)

    step("install")
    adb("install", "-r", "-g", apk, timeout=300)
    adb("logcat", "-c", check=False)
    open_app()
    see("^Join$")
    shot("start")

    step("join with a code shared from another app")
    shell(
        "am start -W -a android.intent.action.SEND -t text/plain "
        f"-n {APP}/.MainActivity --es android.intent.extra.TEXT 'Join me: {invite} soon'"
    )
    see("^retail1")
    shell("input keyevent 111")
    shot("join")
    scroll_tap("^Join$")
    # Android's own question
    tap("^OK$")
    phone = until("the phone is online here", phone_online)
    ip = phone["ip"]
    see("^Connected$")
    time.sleep(3)
    shot("connected")
    both_ways(me, ip)
    print("path:", api("GET", "/status")["peers"][0].get("path"))

    step("the internet still goes around the tunnel")
    assert "tun" not in shell("ip route get 1.1.1.1 uid 2000"), shell("ip rule; ip route show table all")
    until("a website answers", website)

    step("a file from this computer")
    data = os.urandom(3_000_000)
    got = {}

    def send_to_phone(name, answer):
        s = socket.create_connection((ip, FILE_PORT), timeout=20)
        s.sendall(json.dumps({"name": name, "size": len(data)}).encode() + b"\n")
        see(re.escape(name))
        if answer == "Accept":
            shot("offer")
        tap(f"^{answer}$")
        s.settimeout(30)
        word = s.makefile("rb").readline().strip()
        got[name] = word
        if word == b"ok":
            s.sendall(data)
            s.shutdown(socket.SHUT_WR)
            s.settimeout(60)
        s.close()
        return word

    assert send_to_phone("사진 1.bin", "Accept") == b"ok"
    want = hashlib.sha256(data).hexdigest()
    until("the file is whole", lambda: want in shell("sha256sum /sdcard/Download/*1.bin"), 40)
    assert send_to_phone("no.bin", "Decline") == b"no"
    scroll_tap("^Clear$")

    step("a file from the phone")
    mine = os.urandom(2_000_000)
    with open(f"{out}/mine.bin", "wb") as f:
        f.write(mine)
    adb("push", f"{out}/mine.bin", "/sdcard/Download/mine.bin")
    os.remove(f"{out}/mine.bin")
    shell(
        "content call --uri content://media --method scan_volume --arg external_primary",
        check=False,
    )
    # Before Android 11
    shell(
        "am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE "
        "-d file:///sdcard/Download/mine.bin",
        check=False,
    )
    row = until(
        "the phone lists the file",
        lambda: re.search(
            r"_id=(\d+)",
            shell(
                "content query --uri content://media/external/downloads --projection _id "
                "--where \"_display_name='mine.bin'\""
            ),
        ),
    )
    uri = f"content://media/external/downloads/{row.group(1)}"
    host = api("GET", "/status")["self_node"]["hostname"]
    shell(
        f"am start -W -a android.intent.action.SEND -t application/octet-stream -n {APP}/.MainActivity "
        f"--eu android.intent.extra.STREAM {uri} -d {uri} --grant-read-uri-permission"
    )
    see("^Send to a device$")
    shot("share")
    scroll_tap(f"^{re.escape(host)}$")
    offer = until("the offer arrives", lambda: api("GET", "/status").get("file_offers"))[0]
    assert (offer["name"], offer["size"]) == ("mine.bin", len(mine)), offer
    assert api("POST", f"/files/{offer['id']}/accept", raw=True) == mine

    step("an exit node")
    run("sudo", retail, "set", "--advertise-exit-node", "true")
    open_app()
    shell("input swipe 500 700 500 1700 300")
    time.sleep(4)
    scroll_tap(f"^{re.escape(host)}$")
    see("^Use as exit node$")
    time.sleep(2)
    shot("device")
    # The last line is above the system's buttons, 48 dp high in the emulator
    size = re.findall(r"(\d+)x(\d+)", shell("wm size"))[-1]
    density = int(re.findall(r"\d+", shell("wm density"))[-1])
    last = int(re.findall(r"\d+", see("^Received$")["bounds"])[3])
    assert last < int(size[1]) - 48 * density / 160, (last, size, density)
    tap("^Use as exit node$")
    see("^internet via exit node$")
    shot("exit")
    until("internet goes into the tunnel", lambda: "tun" in shell("ip route get 1.1.1.1 uid 2000"))
    until("a website answers through the exit node", website)
    both_ways(me, ip)
    tap("^Exit node$")
    time.sleep(1)
    shot("exits")
    tap("^None$")
    see("^Connected$")
    until("internet is direct again", lambda: "tun" not in shell("ip route get 1.1.1.1 uid 2000"))
    both_ways(me, ip)

    step("another network")
    if leave_wifi():
        both_ways(me, ip)
    else:
        # Nothing the app could use, so nothing to learn about it here; that
        # it comes back is still tested
        print("NOT TESTED: the emulator has no mobile network")
        print(shell("dumpsys connectivity | grep -m 20 NetworkAgentInfo", check=False))
    shell("svc wifi enable")
    time.sleep(5)
    both_ways(me, ip)

    step("off and on")
    tap("^Disconnect$")
    see("^Connect$")
    until("the notification is gone", lambda: f"{APP}/.RetailService" not in shell(f"dumpsys activity services {APP}"))
    shot("off")
    tap("^Connect$")
    see("^Connected$")
    both_ways(me, ip)

    step("connected with the app closed, and what it uses")
    shell("input keyevent 4; input keyevent 3")
    time.sleep(5)
    before = cpu()
    time.sleep(20)
    used = cpu() - before
    print(f"at rest: {used:.2f} s of 20")
    # It would empty the battery
    assert used < 2, used
    both_ways(me, ip)
    print(shell(f"dumpsys meminfo {APP} | grep -E 'TOTAL|Native Heap|Dalvik Heap|Views|Activities'"))

    step("dark")
    shell("cmd uimode night yes")
    open_app()
    see("^Connected$")
    shot("dark")

    step("after a restart of the phone")
    adb("reboot")
    time.sleep(10)
    adb("wait-for-device", timeout=300)
    until("the phone started", lambda: shell("getprop sys.boot_completed") == "1", 300)
    both_ways(me, ip, 180)

    step("leaving")
    shell("input keyevent 82")
    open_app()
    see("^Connected$", 120)
    tap("^Settings$")
    time.sleep(1)
    shot("settings")
    tap(r"^\d+\.\d+\.\d+\.\d+:\d+$")
    tap("(?i)^log out$")
    see("^Join$")

    said = adb("logcat", "-d", "-b", "crash")
    assert APP not in said, said[-3000:]


try:
    main()
    print("ALL PASSED")
except BaseException as e:
    print(f"FAILED: {e}", flush=True)
    try:
        shot("failed")
        print("screen:", texts())
        print(shell("logcat -d -s retail:V AndroidRuntime:E DEBUG:E System.err:W ActivityTaskManager:I")[-9000:])
    except Exception as e2:
        print("no screen:", e2)
    print(run("sudo", "iptables-save", "-c", check=False)[:6000])
    with open(f"{out}/logcat.txt", "w") as f:
        f.write(adb("logcat", "-d", check=False))
    raise
finally:
    # Ours only: started above with this folder
    subprocess.run(["sudo", "pkill", "-f", "state-dir /var/lib/retail-test"])
