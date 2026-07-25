import socket, time, sys, json

HOST = "10.249.2.39"; PORT = 2202
DURATION = float(sys.argv[1]) if len(sys.argv) > 1 else 240.0
OUT = sys.argv[2] if len(sys.argv) > 2 else "rf_walk.log"

# Slow-poll fields (per second) for the linked-transmitter state that isn't in SAMPLE
POLL = ["BATT_BARS","BATT_CHARGE","BATT_HEALTH","BATT_RUN_TIME","BATT_TYPE",
        "RF_ANTENNA","RX_RF_LVL","RF_INT_DET","TX_TYPE","TX_RF_PWR",
        "TX_MUTE_STATUS","TX_DEVICE_ID","TX_OFFSET","AUDIO_LVL"]

s = socket.socket(); s.settimeout(3.0); s.connect((HOST, PORT))
log = open(OUT, "w", buffering=1)
t0 = time.monotonic()
def stamp(): return round(time.monotonic() - t0, 3)
def w(kind, payload): log.write(json.dumps({"t": stamp(), "k": kind, "v": payload}) + "\n")

w("meta", {"host": HOST, "wall": time.time(), "duration": DURATION, "chan": 1})

def read_avail(maxt):
    s.settimeout(maxt); end = time.monotonic() + maxt; got = b""
    while time.monotonic() < end:
        try:
            d = s.recv(8192)
            if not d: break
            got += d
        except socket.timeout: break
    return got

def emit(raw):
    for msg in raw.decode("latin-1").replace(">", ">\n").splitlines():
        msg = msg.strip()
        if msg: w("msg", msg)

try:
    # Enable metering push on channel 1 at 100 ms
    s.sendall(b"< SET 1 METER_RATE 00100 >")
    emit(read_avail(0.2))
    next_poll = time.monotonic()
    while time.monotonic() - t0 < DURATION:
        emit(read_avail(0.2))          # drain SAMPLE stream
        if time.monotonic() >= next_poll:
            for p in POLL:
                s.sendall(f"< GET 1 {p} >".encode())
            emit(read_avail(0.25))
            next_poll += 1.0
finally:
    # METER_RATE is device-persistent. Resetting it on THIS (flooded) socket was observed
    # to fail after a long capture; a FRESH connection resets reliably. So tear down on a
    # clean socket and read back to confirm.
    s.close()
    ok = False
    try:
        r = socket.socket(); r.settimeout(3.0); r.connect((HOST, PORT))
        r.sendall(b"< SET 1 METER_RATE 00000 >")
        time.sleep(0.3)
        r.sendall(b"< GET 1 METER_RATE >")
        rb = b""; r.settimeout(0.6); end = time.monotonic() + 0.6
        while time.monotonic() < end:
            try:
                d = r.recv(8192)
                if not d: break
                rb += d
            except socket.timeout: break
        r.close()
        reps = [x for x in rb.decode("latin-1").replace(">", ">\n").splitlines() if "METER_RATE" in x]
        ok = bool(reps) and "00000" in reps[-1]
        w("meta", {"reset_readback": reps[-1].strip() if reps else None})
    except Exception as e:
        w("meta", {"reset_error": str(e)})
    w("meta", {"done": True, "meter_reset_ok": ok})
    log.close()
