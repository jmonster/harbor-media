"""Byte-identical downloads in both directions between hm and libtorrent 2.x over TCP.

Usage: libtorrent-interop.py <hm binary> <scratch dir>
"""
import os
import pathlib
import shutil
import subprocess
import sys
import time

import libtorrent as lt

HM, SCRATCH = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
DEADLINE = 60  # seconds: 25 MB over loopback takes well under one.


def fixture(root: pathlib.Path) -> list[pathlib.Path]:
    root.mkdir(parents=True)
    files = [root / "show" / "stream.mp4", root / "show" / "original.mkv"]
    files[0].parent.mkdir()
    files[0].write_bytes(os.urandom(20_000_123))
    files[1].write_bytes(os.urandom(5_100_000))
    return files


def session(port: int) -> lt.session:
    return lt.session({
        "listen_interfaces": f"127.0.0.1:{port}",
        "enable_dht": False, "enable_lsd": False, "enable_upnp": False, "enable_natpmp": False,
        "alert_mask": lt.alert.category_t.status_notification | lt.alert.category_t.error_notification,
        "allow_multiple_connections_per_ip": True,
        # This check is about TCP and the plaintext wire.
        "enable_outgoing_utp": False, "enable_incoming_utp": False,
        "out_enc_policy": int(lt.enc_policy.pe_disabled), "in_enc_policy": int(lt.enc_policy.pe_disabled),
    })


def wait_finished(ses: lt.session, handle: lt.torrent_handle) -> None:
    end = time.monotonic() + DEADLINE
    while time.monotonic() < end:
        if handle.status().is_seeding:
            return
        if ses.wait_for_alert(1000) is not None:
            for alert in ses.pop_alerts():
                if isinstance(alert, (lt.torrent_error_alert, lt.file_error_alert)):
                    raise SystemExit(f"libtorrent: {alert.message()}")
    raise SystemExit(f"libtorrent did not finish: {handle.status().state} {handle.status().progress:.2%}")


def same(a: pathlib.Path, b: pathlib.Path) -> None:
    if a.stat().st_size != b.stat().st_size or a.read_bytes() != b.read_bytes():
        raise SystemExit(f"{b} differs from {a}")


def main() -> None:
    shutil.rmtree(SCRATCH, ignore_errors=True)
    src = fixture(SCRATCH / "src")
    torrent = SCRATCH / "show.torrent"
    ih = subprocess.check_output([HM, "make", *src, "--name", "show", "-o", torrent, "--store", SCRATCH / "hm-seed"], text=True).strip()
    info = lt.torrent_info(str(torrent))
    if info.info_hashes().has_v1() or not info.info_hashes().has_v2():
        raise SystemExit("hm made a torrent libtorrent does not read as v2-only")
    if str(info.info_hashes().v2) != ih:
        raise SystemExit(f"libtorrent's infohash {info.info_hashes().v2} differs from hm's {ih}")

    # hm seeds, libtorrent downloads.
    seeder = subprocess.Popen([HM, "seed", torrent, "--store", SCRATCH / "hm-seed", "--tcp", "127.0.0.1:0"], stdout=subprocess.PIPE, text=True)
    try:
        port = int(seeder.stdout.readline().rsplit(":", 1)[1])
        ses = session(0)
        params = lt.add_torrent_params()
        params.ti, params.save_path = info, str(SCRATCH / "lt-get")
        handle = ses.add_torrent(params)
        handle.connect_peer(("127.0.0.1", port))
        start = time.monotonic()
        wait_finished(ses, handle)
        print(f"libtorrent downloaded from hm in {time.monotonic() - start:.2f} s")
        for f in src:
            same(f, SCRATCH / "lt-get" / "show" / f.name)
    finally:
        seeder.kill()
        seeder.wait()

    # hm seeds, libtorrent downloads over uTP only (BEP 29).
    seeder = subprocess.Popen([HM, "seed", torrent, "--store", SCRATCH / "hm-seed", "--tcp", "127.0.0.1:0"], stdout=subprocess.PIPE, text=True)
    try:
        port = int(seeder.stdout.readline().rsplit(":", 1)[1])
        ses = session(0)
        ses.apply_settings({"enable_outgoing_utp": True, "enable_outgoing_tcp": False})
        params = lt.add_torrent_params()
        params.ti, params.save_path = info, str(SCRATCH / "lt-utp")
        handle = ses.add_torrent(params)
        handle.connect_peer(("127.0.0.1", port))
        start = time.monotonic()
        wait_finished(ses, handle)
        print(f"libtorrent downloaded from hm over uTP in {time.monotonic() - start:.2f} s")
        for f in src:
            same(f, SCRATCH / "lt-utp" / "show" / f.name)
    finally:
        seeder.kill()
        seeder.wait()

    # libtorrent seeds, hm downloads.
    ses = session(0)
    params = lt.add_torrent_params()
    params.ti, params.save_path, params.flags = info, str(SCRATCH / "src"), lt.torrent_flags.seed_mode
    handle = ses.add_torrent(params)
    end = time.monotonic() + DEADLINE
    while not handle.status().is_seeding and time.monotonic() < end:
        ses.wait_for_alert(500)
        ses.pop_alerts()
    port = ses.listen_port()
    start = time.monotonic()
    out = subprocess.run([HM, "get", torrent, "--peer", f"127.0.0.1:{port}", "--store", SCRATCH / "hm-get"], capture_output=True, text=True, timeout=DEADLINE)
    if out.returncode != 0 or out.stdout.strip() != "complete":
        raise SystemExit(f"hm get failed: {out.stdout} {out.stderr}")
    print(f"hm downloaded from libtorrent in {time.monotonic() - start:.2f} s")
    for f in src:
        same(f, SCRATCH / "hm-get" / ih / "files" / "show" / f.name)
    ses.apply_settings({"enable_incoming_utp": True})
    start = time.monotonic()
    out = subprocess.run([HM, "get", torrent, "--utp", "--peer", f"127.0.0.1:{port}", "--store", SCRATCH / "hm-get-utp"], capture_output=True, text=True, timeout=DEADLINE)
    if out.returncode != 0 or out.stdout.strip() != "complete":
        raise SystemExit(f"hm get over uTP failed: {out.stdout} {out.stderr}")
    print(f"hm downloaded from libtorrent over uTP in {time.monotonic() - start:.2f} s")
    for f in src:
        same(f, SCRATCH / "hm-get-utp" / ih / "files" / "show" / f.name)
    print("byte-identical in both directions, over TCP and uTP")
    shutil.rmtree(SCRATCH)


main()
