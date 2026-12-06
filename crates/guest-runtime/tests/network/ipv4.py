#!/usr/bin/env python3
"""Exercise host0 IPv4 and its diagnostics in disposable namespaces."""

from contextlib import suppress
import ctypes
import errno
from functools import partial
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time


SERVER = "192.0.2.1"
GUEST = "192.0.2.43"
CLIENT_ID = "0102030405060708090a0b0c0d0e0f10"
COOKIE = b"\x63\x82\x53\x63"
IP_PKTINFO = 8


def run(*argv):
    subprocess.run(argv, check=True)


def install_shell(root):
    shell = Path("/bin/sh").resolve()
    shutil.copy2(shell, root / "bin/sh")
    for line in subprocess.check_output(["ldd", shell], text=True).splitlines():
        library = next((field for field in line.split() if field.startswith("/")), None)
        if library:
            destination = root / library.lstrip("/")
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(library, destination)


def guest(root, ready, start, control, host_netns, mode):
    libc = ctypes.CDLL(None, use_errno=True)
    namespaces = 0x40000000 | 0x20000000 | 0x04000000 | 0x00020000  # net, pid, uts, mount
    if libc.unshare(namespaces) != 0:
        raise OSError(ctypes.get_errno(), "create guest namespaces")
    os.write(ready, b"1")
    os.close(ready)
    assert os.read(start, 1) == b"1"
    os.close(start)
    init = os.fork()
    if init:
        _, status = os.waitpid(init, 0)
        os._exit(os.waitstatus_to_exitcode(status) & 0xff)
    run("mount", "--make-rprivate", "/")
    run("mount", "-t", "proc", "proc", root / "proc")
    run("mount", "--bind", "/dev/null", root / "dev/null")
    os.dup2(control, 0)
    os.close(control)
    os.chroot(root)
    os.chdir("/")
    environment = {
        "container": "systemd-nspawn",
        "LASPER_GUEST_HOST_NETNS": str(host_netns),
        "PATH": "/bin:/usr/bin",
    }
    if mode in ("init", "crash"):
        os.execve("/lib/systemd/systemd", ["/lib/systemd/systemd", "probe"], environment)
    environment["LASPER_GUEST_NETWORK_IPV4"] = "0"
    arguments = {
        "wrap": ["wrap", "--network-ipv4", "--", "/sbin/init", "probe", "--network-ipv4"],
        "broker": ["--broker", "/var/opt/lasper", "--network-ipv4"],
    }[mode]
    os.execve("/runtime", ["/runtime", *arguments], environment)


def options(packet):
    assert packet[:3] == b"\x01\x01\x06" and packet[236:240] == COOKIE
    values = {}
    offset = 240
    while offset < len(packet):
        kind = packet[offset]
        offset += 1
        if kind == 0:
            continue
        if kind == 255:
            return values
        length = packet[offset]
        offset += 1
        values[kind] = packet[offset:offset + length]
        offset += length
    raise ValueError("request omitted DHCP End")


def receive(server, kind, destination=None, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        server.settimeout(max(0.001, deadline - time.monotonic()))
        try:
            packet, ancillary, _, sender = server.recvmsg(4096, socket.CMSG_SPACE(12))
        except TimeoutError:
            break
        values = options(packet)
        address = next(socket.inet_ntoa(data[8:12]) for level, name, data in ancillary
                       if level == socket.IPPROTO_IP and name == IP_PKTINFO)
        if values.get(53) == bytes([kind]) and (destination is None or destination == address):
            return packet, sender, values
    raise TimeoutError(f"DHCP request type {kind} did not arrive")


def reply_payload(request, kind, lifetime, extra_options=(), server_identifier=SERVER):
    message = bytearray(240)
    message[0:3] = b"\x02\x01\x06"
    message[4:8] = request[4:8]
    if kind != 6:
        message[16:20] = socket.inet_aton(GUEST)
    message[28:34] = request[28:34]
    message[236:240] = COOKIE
    properties = {
        53: bytes([kind]),
        54: socket.inet_aton(server_identifier),
        1: socket.inet_aton("255.255.255.0"),
        51: struct.pack("!I", lifetime),
        58: struct.pack("!I", 2),
        59: struct.pack("!I", 4),
        3: socket.inet_aton("192.0.2.254"),
        121: b"\0" + socket.inet_aton(SERVER),
        42: socket.inet_aton("192.0.2.9"),
        12: b"dhcp-guest",
    }
    for field, value in properties.items():
        message.extend(bytes([field, len(value)]) + value)
    for field, value in extra_options:
        message.extend(bytes([field, len(value)]) + value)
    message.append(255)
    return bytes(message)


def reply(
    server, request, kind, lifetime, direct=False, extra_options=(), server_identifier=SERVER
):
    message = reply_payload(request, kind, lifetime, extra_options, server_identifier)
    server.sendto(message, (GUEST if direct else "255.255.255.255", 68))


def internet_checksum(data):
    if len(data) % 2:
        data += b"\0"
    total = sum(word for (word,) in struct.iter_unpack("!H", data))
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    return ~total & 0xffff


def send_unicast_frame(_server, message):
    # networkd uses a packet socket to deliver the reply directly to chaddr.
    source = socket.inet_aton(SERVER)
    destination = message[16:20]
    udp_length = 8 + len(message)
    udp = struct.pack("!HHHH", 67, 68, udp_length, 0)
    pseudo_header = struct.pack("!4s4sxBH", source, destination, socket.IPPROTO_UDP, udp_length)
    checksum = internet_checksum(pseudo_header + udp + message)
    udp = udp[:6] + struct.pack("!H", checksum or 0xffff)
    ip = struct.pack(
        "!BBHHHBBH4s4s", 0x45, 0, 20 + udp_length, 0, 0, 64, socket.IPPROTO_UDP, 0,
        source, destination,
    )
    ip = ip[:10] + struct.pack("!H", internet_checksum(ip)) + ip[12:]
    with socket.socket(socket.AF_PACKET, socket.SOCK_DGRAM) as link:
        link.sendto(ip + udp + message, ("guest-peer", 0x0800, 0, 0, message[28:34]))


def send_unicast_with_neighbor(server, message):
    # dnsmasq populates the IPv4 neighbor entry with chaddr before sending UDP.
    destination = socket.inet_ntoa(message[16:20])
    mac = message[28:34].hex(":")
    run(
        "ip", "neigh", "replace", destination, "lladdr", mac,
        "dev", "guest-peer", "nud", "reachable",
    )
    server.sendto(message, (destination, 68))


def wait_for(predicate, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.05)
    raise TimeoutError("guest did not reach the expected state")


def children(pid):
    return [int(pid) for pid in Path(f"/proc/{pid}/task/{pid}/children").read_text().split()]


def network_state(driver, *arguments):
    return json.loads(subprocess.check_output(["nsenter", "-t", str(driver), "-n", "ip", "-4", "-j", *arguments]))


def addresses(driver):
    return {address["local"] for link in network_state(driver, "address", "show", "dev", "host0")
            for address in link.get("addr_info", [])}


def host0_status(root, state):
    path = root / "var/opt/lasper/host0.status"
    try:
        status = dict(line.split("=", 1) for line in path.read_text().splitlines())
    except FileNotFoundError:
        return None
    return status if status.get("STATE") == state else None


def exercise_namespace_ownership(runtime, own_network):
    with tempfile.TemporaryDirectory(prefix="lasper-network-namespace-") as directory:
        root = Path(directory)
        runtime_dir = Path("var/opt/lasper")
        (root / runtime_dir).mkdir(mode=0o700, parents=True)
        # Root in the nested namespace may lack access to the workspace.
        executable = root / "runtime"
        shutil.copyfile(runtime, executable)
        executable.chmod(0o700)
        # The inherited network belongs to the test runner's user namespace.
        # Creating the network together with the new user namespace changes its owner.
        command = ["unshare", "--user", "--map-root-user"]
        if own_network:
            command.append("--net")
        command.extend(["--", "./runtime", "--broker", runtime_dir, "--network-ipv4"])
        environment = {"container": "systemd-nspawn", "PATH": "/bin:/usr/bin"}
        state = "waiting-for-host0" if own_network else "exited"
        with subprocess.Popen(command, cwd=root, env=environment) as broker:
            def status_after_start():
                if (code := broker.poll()) is not None:
                    raise subprocess.CalledProcessError(code, command)
                return host0_status(root, state)

            try:
                status = wait_for(status_after_start)
                if not own_network:
                    assert status["LAST_OPERATION"] == "verify guest network namespace", status
                    assert status["LAST_ERRNO"] == str(errno.EPERM), status
            finally:
                broker.terminate()
                try:
                    broker.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    broker.kill()
                    raise
        assert broker.returncode == 0, broker.returncode


def add_veth(driver):
    run("ip", "link", "add", "guest-peer", "type", "veth", "peer", "name", "host0", "netns", str(driver))
    run("ip", "address", "add", SERVER + "/24", "dev", "guest-peer")


def acquire(server, lifetime, timeout=12, offer_delay=0, retry_request=False):
    discover, _, identity = receive(server, 1, "255.255.255.255", timeout)
    assert identity[61][5:] == bytes.fromhex("00020000ab11617740de1342c3a2")
    assert discover[10:12] == b"\0\0"
    discover_secs = int.from_bytes(discover[8:10], "big")
    assert discover_secs >= 1
    if offer_delay:
        time.sleep(offer_delay)
    reply(server, discover, 2, lifetime)
    request, _, values = receive(server, 3, "255.255.255.255", timeout)
    assert request[10:12] == b"\0\0"
    request_secs = int.from_bytes(request[8:10], "big")
    assert request_secs >= discover_secs
    if offer_delay:
        assert request_secs > discover_secs
    assert values[50] == socket.inet_aton(GUEST) and values[54] == socket.inet_aton(SERVER)
    if retry_request:
        retry, _, retry_values = receive(server, 3, "255.255.255.255", timeout)
        assert retry[4:8] == request[4:8]
        assert retry_values[50] == values[50] and retry_values[54] == values[54]
        assert int.from_bytes(retry[8:10], "big") > request_secs
        request = retry
    reply(server, request, 5, lifetime)
    return request[4:8], int.from_bytes(request[8:10], "big")


def exercise(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: (root / "init-ready").read_text().strip() == "1:probe" if (root / "init-ready").exists() else False)
    wait_for(lambda: (runtime_dir / "guest-exec.sock").is_socket())
    xid, acquisition_secs = acquire(server, 8, offer_delay=2.25, retry_request=True)
    lease = runtime_dir / "host0.lease"
    wait_for(lease.is_file)
    wait_for(lambda: host0_status(root, "bound"))
    assert f"ADDRESS={GUEST}/24" in lease.read_text()
    assert "NTP=192.0.2.9" in lease.read_text()
    initial = lease.read_text()
    address_info = network_state(driver, "address", "show", "dev", "host0")[0]["addr_info"]
    assert any(addr["local"] == GUEST and addr["prefixlen"] == 24 for addr in address_info)
    routes = network_state(driver, "route", "show", "dev", "host0")
    assert any(route["dst"] == "default" and route["gateway"] == SERVER and route["metric"] == 1024 for route in routes)
    assert not any(route.get("gateway") == "192.0.2.254" for route in routes)
    run("nsenter", "-t", str(driver), "-n", "ping", "-4", "-c", "1", "-W", "2", SERVER)
    renewal, sender, renewed = receive(server, 3, SERVER)
    assert sender[0] == GUEST and renewal[10:12] == b"\0\0"
    assert renewal[4:8] == xid
    assert int.from_bytes(renewal[8:10], "big") > acquisition_secs
    assert 50 not in renewed and 54 not in renewed
    reply(server, renewal, 5, 8, direct=True)
    wait_for(lambda: lease.read_text() != initial)
    rebind, sender, rebound = receive(server, 3, "255.255.255.255")
    assert rebind[12:16] == socket.inet_aton(GUEST) and sender[0] == GUEST
    assert rebind[4:8] == xid
    assert int.from_bytes(rebind[8:10], "big") > int.from_bytes(renewal[8:10], "big")
    assert rebind[10:12] == b"\0\0"
    assert 50 not in rebound and 54 not in rebound
    wait_for(lambda: host0_status(root, "rebinding"))
    wait_for(lambda: not lease.exists())
    wait_for(lambda: any(address.startswith("169.254.") for address in addresses(driver)), timeout=24)
    wait_for(lambda: (host0_status(root, "selecting") or {}).get("IPV4LL", "").startswith("169.254."))
    assert GUEST not in addresses(driver)
    assert not any(route["dst"] == "default" for route in network_state(driver, "route", "show", "dev", "host0"))
    acquire(server, 20, timeout=35)
    wait_for(lease.is_file)
    assert addresses(driver) == {GUEST}
    renewal, _, _ = receive(server, 3, SERVER)
    reply(server, renewal, 6, 20, direct=True)
    wait_for(lambda: not lease.exists())
    assert GUEST not in addresses(driver)
    acquire(server, 20)
    wait_for(lease.is_file)
    run("ip", "link", "set", "guest-peer", "down")
    wait_for(lambda: not lease.exists())
    wait_for(lambda: host0_status(root, "waiting-for-carrier"))
    assert not addresses(driver)
    run("ip", "link", "set", "guest-peer", "up")
    acquire(server, 20)
    wait_for(lease.is_file)
    init, = children(driver)
    broker, = children(init)
    os.kill(broker, signal.SIGTERM)
    release, sender, release_options = receive(server, 7)
    assert release[12:16] == socket.inet_aton(GUEST) and sender[0] == GUEST
    assert int.from_bytes(release[8:10], "big") >= 1
    assert release_options[54] == socket.inet_aton(SERVER)
    wait_for(lambda: not lease.exists())
    assert GUEST not in addresses(driver)
    stopped = wait_for(lambda: host0_status(root, "stopped"))
    assert stopped["BROKER_STOP_REQUESTED"] == "yes" and stopped["EXIT_CODE"] == "0"
    log = (runtime_dir / "host0.log").read_text()
    for event in ("state=rebinding", "lease expired", "ipv4ll=169.254.", "DHCPv4 NAK", "link lost or changed"):
        assert event in log, (event, log)
    assert (root / "etc/resolv.conf").read_text() == "nameserver 192.0.2.53\n"
    print("guest IPv4: PID 1, classless routes, renewal, rebind, expiry, NAK, IPv4LL, link flap and release passed", flush=True)


def exercise_explicit(root, driver, server, mode):
    if mode == "wrap":
        marker = root / "init-ready"
        wait_for(lambda: marker.exists() and marker.read_text().strip() == "1:probe:--network-ipv4")
    wait_for((root / "var/opt/lasper/guest-exec.sock").is_socket)
    acquire(server, 20)
    wait_for(lambda: GUEST in addresses(driver))
    init, = children(driver)
    if mode == "wrap":
        broker, = children(init)
    else:
        broker = init
    os.kill(broker, signal.SIGTERM)
    _, sender, _ = receive(server, 7)
    assert sender[0] == GUEST
    if mode == "wrap":
        print("guest IPv4: Boot=no wrap acquired and released a lease with diagnostics unavailable", flush=True)
    else:
        print("guest IPv4: Boot=no broker acquired and released a lease", flush=True)


def exercise_crash(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: host0_status(root, "waiting-for-host0"))
    with subprocess.Popen([
        "nsenter", "-t", str(driver), "-n", sys.executable, "-c",
        "import socket, sys\n"
        "s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n"
        "s.bind(('0.0.0.0', 68))\n"
        "print('ready', flush=True)\n"
        "sys.stdin.read()\n",
    ], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as holder:
        assert holder.stdout.readline() == b"ready\n"
        add_veth(driver)
        server.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, b"guest-peer\0")
        wait_for(lambda: host0_status(root, "waiting-for-carrier"))
        run("ip", "link", "set", "guest-peer", "up")

        def port_conflict():
            status = host0_status(root, "retrying")
            if status and int(status.get("ERROR_OCCURRENCES", 0)) >= 2:
                return status
            return None

        status = wait_for(port_conflict)
        assert status["LAST_OPERATION"] == "bind DHCPv4 UDP port 68"
        assert status["LAST_ERRNO"] == str(errno.EADDRINUSE)
        holder.stdin.close()
        assert holder.wait(timeout=5) == 0
    acquire(server, 120)
    wait_for(lambda: host0_status(root, "bound"))
    lease = runtime_dir / "host0.lease"
    wait_for(lease.is_file)
    init, = children(driver)
    broker, = children(init)
    client, = children(broker)
    os.kill(client, signal.SIGKILL)
    stopped = wait_for(lambda: host0_status(root, "exited"))
    assert stopped["BROKER_STOP_REQUESTED"] == "no"
    assert stopped["EXIT_SIGNAL"] == str(signal.SIGKILL)
    assert stopped["LAST_STATE"] == "bound"
    assert stopped["LAST_ERRNO"] == str(errno.EADDRINUSE)
    assert not lease.exists()
    assert not children(broker)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.connect(str(runtime_dir / "guest-exec.sock"))
    print("guest IPv4: wait states, UDP conflict recovery and unexpected exit diagnostics passed", flush=True)


def exercise_broker_exit(root, driver, server, runtime):
    runtime_dir = root / "var/opt/lasper"
    lease = runtime_dir / "host0.lease"
    dhcp_routes = ("route", "show", "dev", "host0", "proto", "dhcp")
    acquire(server, 120)
    wait_for(lambda: host0_status(root, "bound"))
    assert lease.is_file() and GUEST in addresses(driver)
    assert network_state(driver, *dhcp_routes)
    init, = children(driver)
    broker, = children(init)
    client, = children(broker)
    command = [runtime, "--broker", runtime_dir]

    with (
        os.fdopen(os.pidfd_open(broker), "rb") as broker_fd,
        os.fdopen(os.pidfd_open(client), "rb") as client_fd,
    ):
        # Keep the network child alive after the broker dies so the takeover
        # attempt happens while the child still owns the lease and lock.
        signal.pidfd_send_signal(client_fd.fileno(), signal.SIGSTOP)
        try:
            status = Path(f"/proc/{client}/status")
            wait_for(lambda: "State:\tT" in status.read_text())
            signal.pidfd_send_signal(broker_fd.fileno(), signal.SIGKILL)
            assert select.select([broker_fd], [], [], 8)[0], "broker did not exit"

            rejected = subprocess.run(command, capture_output=True, text=True, timeout=5)
            lock_error = f"create broker listener (errno {errno.EAGAIN})"
            assert rejected.returncode != 0 and lock_error in rejected.stderr, rejected
        finally:
            with suppress(ProcessLookupError):
                signal.pidfd_send_signal(client_fd.fileno(), signal.SIGCONT)

        release, sender, _ = receive(server, 7)
        assert release[12:16] == socket.inet_aton(GUEST) and sender[0] == GUEST
        assert select.select([client_fd], [], [], 8)[0], "network child did not exit"

    assert not lease.exists()
    assert GUEST not in addresses(driver)
    routes = network_state(driver, *dhcp_routes)
    assert not routes, routes

    with subprocess.Popen(command) as replacement:
        try:
            def connects():
                if (code := replacement.poll()) is not None:
                    raise subprocess.CalledProcessError(code, command)
                return connection.connect_ex(listener) == 0

            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
                listener = str(runtime_dir / "guest-exec.sock")
                wait_for(connects)
        finally:
            replacement.terminate()
            try:
                replacement.wait(timeout=5)
            except subprocess.TimeoutExpired:
                replacement.kill()
                raise
    assert replacement.returncode == 0, replacement.returncode
    print("guest IPv4: broker death preserves the runtime lock through lease cleanup", flush=True)


def exercise_unicast_acquisition(root, driver, server, send_reply):
    for request_kind, reply_kind in ((1, 2), (3, 5)):
        request, _, _ = receive(server, request_kind, "255.255.255.255")
        assert request[10:12] == b"\0\0"
        assert request[12:16] == b"\0" * 4
        assert not addresses(driver)
        send_reply(server, reply_payload(request, reply_kind, 120))

    lease = root / "var/opt/lasper/host0.lease"
    wait_for(lease.is_file)
    assert f"ADDRESS={GUEST}/24" in lease.read_text()
    assert addresses(driver) == {GUEST}


def exercise_duplicate_routes(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: (root / "init-ready").exists())
    wait_for(lambda: (runtime_dir / "guest-exec.sock").is_socket())
    discover, _, _ = receive(server, 1, "255.255.255.255")
    reply(server, discover, 2, 120)
    request, _, _ = receive(server, 3, "255.255.255.255")
    routes = b"\0" + socket.inet_aton(SERVER) + b"\0" + socket.inet_aton("192.0.2.2")
    reply(server, request, 5, 120, extra_options=[(121, routes)])
    wait_for(lambda: host0_status(root, "bound"))
    wait_for((runtime_dir / "host0.lease").is_file)
    assert GUEST in addresses(driver)
    print("guest IPv4: duplicate classless defaults did not discard the lease", flush=True)


def exercise_renewal_accepts_server_change(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: (root / "init-ready").exists())
    wait_for(lambda: (runtime_dir / "guest-exec.sock").is_socket())
    acquire(server, 8)
    lease = runtime_dir / "host0.lease"
    wait_for(lease.is_file)
    previous = lease.read_text()
    renewal, _, _ = receive(server, 3, SERVER)
    reply(server, renewal, 5, 8, direct=True, server_identifier="192.0.2.254")
    wait_for(lambda: lease.read_text() != previous)
    assert "SERVER=192.0.2.254" in lease.read_text()
    assert GUEST in addresses(driver)
    print("guest IPv4: renewal ACK server identifier follows networkd", flush=True)


def exercise_rebinding_ignores_foreign_nak(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: (root / "init-ready").exists())
    wait_for(lambda: (runtime_dir / "guest-exec.sock").is_socket())
    acquire(server, 8)
    lease = runtime_dir / "host0.lease"
    wait_for(lease.is_file)
    previous = lease.read_text()
    receive(server, 3, SERVER)
    rebinding, _, _ = receive(server, 3, "255.255.255.255")
    reply(server, rebinding, 6, 8, server_identifier="192.0.2.254")
    reply(server, rebinding, 5, 8, direct=True)
    wait_for(lambda: lease.read_text() != previous)
    assert GUEST in addresses(driver)
    print("guest IPv4: rebinding ignores a NAK from a foreign server", flush=True)


def exercise_preserves_preexisting_route(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: (root / "init-ready").exists())
    wait_for(lambda: (runtime_dir / "guest-exec.sock").is_socket())
    acquire(server, 120)
    lease = runtime_dir / "host0.lease"
    wait_for(lease.is_file)
    wait_for(lambda: host0_status(root, "bound"))
    log = (runtime_dir / "host0.log").read_text()
    assert "host0 could not install DHCPv4 route 0.0.0.0/0 via 192.0.2.1" in log, log
    init, = children(driver)
    broker, = children(init)
    os.kill(broker, signal.SIGTERM)
    receive(server, 7)
    wait_for(lambda: not lease.exists())
    wait_for(lambda: host0_status(root, "stopped"))
    assert GUEST not in addresses(driver)
    routes = network_state(driver, "route", "show", "dev", "host0")
    assert any(
        route.get("dst") == "default"
        and route.get("gateway") == SERVER
        and route.get("protocol") == "dhcp"
        for route in routes
    ), routes
    print("guest IPv4: cleanup preserved the pre-existing DHCP route", flush=True)


def exercise_preserves_preexisting_address(root, driver, server):
    runtime_dir = root / "var/opt/lasper"
    wait_for(lambda: (root / "init-ready").exists())
    wait_for(lambda: (runtime_dir / "guest-exec.sock").is_socket())
    acquire(server, 120)
    lease = runtime_dir / "host0.lease"
    wait_for(lease.is_file)
    wait_for(lambda: host0_status(root, "bound"))
    log = (runtime_dir / "host0.log").read_text()
    assert "host0 using pre-existing address 192.0.2.43/24" in log, log
    assert GUEST in addresses(driver)
    init, = children(driver)
    broker, = children(init)
    os.kill(broker, signal.SIGTERM)
    receive(server, 7)
    wait_for(lambda: not lease.exists())
    wait_for(lambda: host0_status(root, "stopped"))
    assert GUEST in addresses(driver)
    assert not any(
        route.get("dst") == "default"
        for route in network_state(driver, "route", "show", "dev", "host0")
    )
    print("guest IPv4: cleanup preserved the pre-existing address", flush=True)


def scenario(
    runtime,
    mode,
    exercise_function=None,
    preexisting_route=False,
    preexisting_address=False,
):
    with tempfile.TemporaryDirectory(prefix="lasper-dhcp-test-") as directory:
        root = Path(directory)
        for path in ("bin", "dev", "etc", "lib/systemd", "proc", "sbin"):
            (root / path).mkdir(parents=True, exist_ok=True)
        (root / "dev/null").touch()
        (root / "etc/machine-id").write_text(CLIENT_ID + "\n")
        (root / "etc/resolv.conf").write_text("nameserver 192.0.2.53\n")
        install_shell(root)
        shutil.copy2(runtime, root / ("lib/systemd/systemd" if mode in ("init", "crash") else "runtime"))
        runtime_dir = root / "var/opt/lasper"
        runtime_dir.mkdir(mode=0o700, parents=True)
        if mode == "wrap":
            (runtime_dir / "host0.status").mkdir()
            (runtime_dir / "host0.log").mkdir()
        init = root / "sbin/init"
        init.write_text(
            "#!/bin/sh\nprintf '%s:%s%s\\n' \"$$\" \"$1\" \"${2:+:$2}\" > /init-ready\nread -r line\n"
        )
        init.chmod(0o755)
        ready_read, ready_write = os.pipe()
        start_read, start_write = os.pipe()
        control_read, control_write = os.pipe()
        host_netns = os.stat("/proc/self/ns/net").st_ino
        driver = os.fork()
        if not driver:
            os.close(ready_read)
            os.close(start_write)
            os.close(control_write)
            try:
                guest(root, ready_write, start_read, control_read, host_netns, mode)
            except Exception:
                import traceback
                traceback.print_exc()
            os._exit(1)
        os.close(ready_write)
        os.close(start_read)
        os.close(control_read)
        try:
            assert os.read(ready_read, 1) == b"1"
            if mode != "crash":
                add_veth(driver)
                run("ip", "link", "set", "guest-peer", "up")
                if preexisting_route:
                    guest_ip = ("nsenter", "-t", str(driver), "-n", "ip")
                    run(*guest_ip, "link", "set", "host0", "up")
                    run(*guest_ip, "address", "add", "192.0.2.2/24", "dev", "host0")
                    run(
                        *guest_ip, "route", "add",
                        "default", "via", SERVER, "dev", "host0", "metric", "1024",
                        "proto", "dhcp",
                    )
                if preexisting_address:
                    run(
                        "nsenter", "-t", str(driver), "-n", "ip", "address", "add",
                        GUEST + "/24", "dev", "host0",
                    )
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
                server.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
                if mode != "crash":
                    server.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, b"guest-peer\0")
                server.setsockopt(socket.IPPROTO_IP, IP_PKTINFO, 1)
                server.bind(("0.0.0.0", 67))
                os.write(start_write, b"1")
                if mode == "init":
                    (exercise_function or exercise)(root, driver, server)
                elif mode == "crash":
                    exercise_crash(root, driver, server)
                else:
                    exercise_explicit(root, driver, server, mode)
        finally:
            os.close(ready_read)
            os.close(start_write)
            if mode != "broker":
                try:
                    os.write(control_write, b"exit\n")
                except BrokenPipeError:
                    pass
            os.close(control_write)
            try:
                _, status = wait_for(
                    lambda: result if (result := os.waitpid(driver, os.WNOHANG))[0] else None
                )
            except TimeoutError:
                for init_pid in children(driver):
                    try:
                        os.kill(init_pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                os.waitpid(driver, 0)
                raise
        assert os.waitstatus_to_exitcode(status) == 0


def main():
    runtime = Path(sys.argv[1]).resolve(strict=True)
    assert os.getuid() == 0, "run inside an isolated user and network namespace"
    exercise_namespace_ownership(runtime, own_network=True)
    exercise_namespace_ownership(runtime, own_network=False)
    print("guest IPv4: namespace ownership without a host inode reference passed", flush=True)
    for mode in ("init", "wrap", "broker", "crash"):
        scenario(runtime, mode)
    scenario(runtime, "init", partial(exercise_broker_exit, runtime=runtime))
    for description, send_reply in (
        ("Ethernet unicast", send_unicast_frame),
        ("UDP unicast with a neighbor entry", send_unicast_with_neighbor),
    ):
        scenario(runtime, "init", partial(exercise_unicast_acquisition, send_reply=send_reply))
        print(f"guest IPv4: {description} delivered OFFER and ACK before address assignment", flush=True)
    scenario(runtime, "init", exercise_duplicate_routes)
    scenario(runtime, "init", exercise_renewal_accepts_server_change)
    scenario(runtime, "init", exercise_rebinding_ignores_foreign_nak)
    scenario(runtime, "init", exercise_preserves_preexisting_route, preexisting_route=True)
    scenario(runtime, "init", exercise_preserves_preexisting_address, preexisting_address=True)


if __name__ == "__main__":
    main()
