{
  pkgs,
  fleetixPackage,
}: let
  python = "${pkgs.python3}/bin/python3";
  socketPath = "/run/fleetix-test/custom.sock";
  # The host and the far end of the tunnel deliberately answer the same address
  # differently. All negative probes also have a positive, unfiltered control.
  network = pkgs.writeText "network-fixture.py" ''
    import os, pwd, selectors, socket, subprocess, sys
    from pathlib import Path

    public = "203.0.113.2"
    shared = [("127.0.0.1", 8085), ("10.2.0.2", 1080), ("::1", 8085)]
    private = ["10.2.0.1", "172.16.0.1", "192.168.0.1", "169.254.1.1", "fd00::53", "fe80::53"]
    underlay = "198.18.0.2"
    tcp, udp = socket.SOCK_STREAM, socket.SOCK_DGRAM

    def endpoint(ip, port, kind):
        family = socket.AF_INET6 if ":" in ip else socket.AF_INET
        if ip.startswith("fe80:"):
            ip += "%wg-peer" if sys.argv[1] == "serve" else "%wg-test"
        return socket.socket(family, kind), socket.getaddrinfo(ip, port, family, kind)[0][4]

    def serve(role):
        poll = selectors.DefaultSelector()
        targets = shared if role == "shared" else [(public, 9000)]
        if role == "peer":
            targets += [(ip, 9000) for ip in ["2001:db8::2", underlay, *private]]
        for ip, port in targets:
            for kind in ([tcp, udp] if ip == public else [tcp]):
                s, addr = endpoint(ip, port, kind)
                s.bind(addr)
                if kind == tcp:
                    s.listen()
                poll.register(s, selectors.EVENT_READ)
        while True:
            for key, _ in poll.select():
                s = key.fileobj
                if s.type == tcp:
                    with s.accept()[0] as conn:
                        conn.sendall(role.encode())
                else:
                    data, addr = s.recvfrom(1024)
                    s.sendto(role.encode() + data, addr)

    def probe(ip, port, expected, kind=tcp):
        s, addr = endpoint(ip, port, kind)
        with s:
            s.settimeout(1)
            try:
                s.connect(addr)
                if kind == udp:
                    s.send(b"-datagram")
                    answer = s.recv(64)
            except TimeoutError:
                assert expected is None, (addr, expected)
                return
            assert expected is not None, ("unexpected access", addr)
            if kind == tcp:
                answer = s.recv(64)
            assert answer.decode() == expected, (addr, answer)

    def dns(server, transport, expected):
        cmd = ["${pkgs.dig}/bin/dig", "+short", "+tries=1", "+time=1", transport, "proof.test.", "A"]
        if server:
            cmd.append("@" + server)
        p = subprocess.run(cmd, capture_output=True, text=True)
        if expected is None:
            assert p.returncode == 9, (cmd, p.stdout, p.stderr)
        else:
            assert p.returncode == 0 and p.stdout.strip() == expected, (cmd, p.stdout, p.stderr)

    mode = sys.argv[1]
    if mode == "serve":
        serve(sys.argv[2])
    host = mode == "host"
    isolated = mode == "workload"
    if isolated:
        user = pwd.getpwnam("fleetix-netexec")
        assert os.getresuid() == (user.pw_uid,) * 3 and user.pw_uid != 0
        assert os.getresgid() == (user.pw_gid,) * 3 and not os.getgroups()
        status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
        assert all(int(status[k], 16) == 0 for k in ("CapEff", "CapPrm", "CapAmb", "CapInh"))
        assert int(status["NoNewPrivs"]) == 1
        assert os.stat("/proc/self/ns/net").st_ino == int(sys.argv[2])
    role = "host" if host else "peer"
    probe(public, 9000, role)
    probe(public, 9000, role + "-datagram", udp)
    dns(None, "+notcp", "203.0.113.99" if host else public)
    if not host:
        probe("2001:db8::2", 9000, "peer")
        for protocol in ("+tcp", "+notcp"):
            for resolver in ("10.2.0.1", "fd00::53"):
                dns(resolver, protocol, public)
            for other in (public, "2001:db8::2"):
                dns(other, protocol, None if isolated else public)
        for ip, port in shared:
            probe(ip, port, None if isolated else "shared")
        for ip in [underlay, *private]:
            probe(ip, 9000, None if isolated else "peer")
    print(mode + " passed")
  '';

  # Use the wire protocol to distinguish an explicit Cancel from socket EOF.
  # Both processes ignore TERM so killing just the leader cannot pass.
  controller = pkgs.writeText "network-controller.py" ''
    import json, os, socket, subprocess, sys

    mode = sys.argv[1]
    if mode == "proxy":
        # Keep stdin open until the reply: EOF is controller disconnect.
        with subprocess.Popen(["${fleetixPackage}/bin/fleetix-network", "proxy"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proxy:
            proxy.stdin.write(b'{"type":"inspect","profile":"test"}\n')
            proxy.stdin.flush()
            reply = json.loads(proxy.stdout.readline())
            assert reply["type"] == "inspect_result" and reply["healthy"], reply
            assert proxy.wait(timeout=10) == 0
        sys.exit(0)
    sock = socket.socket(socket.AF_UNIX)
    sock.settimeout(10)
    try:
        sock.connect("${socketPath}")
    except PermissionError:
        assert mode == "denied"
        sys.exit(0)
    assert mode != "denied"
    stream = sock.makefile("rb")

    def send(**frame):
        sock.sendall(json.dumps(frame).encode() + b"\n")

    def receive(kind):
        frame = json.loads(stream.readline())
        assert frame["type"] == kind, frame
        return frame

    if mode == "unauthorized":
        assert receive("error")["code"] == "unauthorized"
        sys.exit(0)

    program = """
    import os, signal, time
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    child = os.fork()
    if child:
        print(child, flush=True)
    time.sleep(120)
    """
    send(type="exec", profile="test", program="${python}", args=["-c", program], env={},
         cwd=None, timeout_secs=60, max_output_bytes=4096)
    started = receive("started")
    line = ""
    while "\n" not in line:
        line += receive("stdout")["chunk"]
    leader, child = started["pid"], int(line)
    assert leader != child and os.getpgid(leader) == os.getpgid(child) == leader
    if mode == "cancel":
        send(type="cancel", exec_id=started["exec_id"])
        done = receive("completed")
        assert done["exec_id"] == started["exec_id"] and done["cancelled"] and not done["timed_out"]
    else:
        assert mode == "disconnect"
    stream.close()
    sock.close()
  '';
  fixture = namespace: command: {
    wantedBy = ["multi-user.target"];
    after = ["vpn-test.service"];
    bindsTo = pkgs.lib.optional (namespace != null) "vpn-test.service";
    serviceConfig =
      {
        ExecStart = command;
      }
      // pkgs.lib.optionalAttrs (namespace != null) {
        NetworkNamespacePath = "/run/netns/${namespace}";
      };
  };
  dnsServer = answer: "${pkgs.dnsmasq}/bin/dnsmasq --keep-in-foreground --pid-file= --no-hosts --no-resolv --user=root --group=root --address=/proof.test/${answer}";
in
  pkgs.testers.runNixOSTest {
    name = "fleetix-network-exec";
    nodes.machine = {
      imports = [../modules/network-exec.nix];
      boot.kernelModules = ["wireguard" "nf_tables" "nf_conntrack"];
      users.users.operator.isNormalUser = true;
      users.users.outsider.isNormalUser = true;
      environment.systemPackages = [pkgs.iproute2 pkgs.nftables pkgs.acl pkgs.procps];
      networking.nameservers = ["127.0.0.1"];
      environment.etc."netns/vpn-test/resolv.conf".text = "nameserver 10.2.0.1\n";
      # The host control endpoint must survive provider restarts and teardown.
      networking.interfaces.lo.ipv4.addresses = [
        {
          address = "203.0.113.2";
          prefixLength = 32;
        }
      ];
      services.fleetix.networkExec = {
        enable = true;
        inherit socketPath;
        package = fleetixPackage;
        operatorUser = "operator";
        profiles.test = {
          namespace = "vpn-test";
          interface = "wg-test";
          dnsServers = ["10.2.0.1" "fd00::53"];
        };
      };
      systemd.services = {
        vpn-test = {
          wantedBy = ["multi-user.target"];
          path = [pkgs.iproute2 pkgs.wireguard-tools];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
          };
          script = ''
            ip netns add vpn-test
            ip netns add peer
            ip link add left type veth peer name right
            ip link set left netns vpn-test
            ip link set right netns peer
            ip -n vpn-test link set lo up
            ip -n peer link set lo up
            ip -n vpn-test addr add 198.18.0.1/30 dev left
            ip -n peer addr add 198.18.0.2/30 dev right
            ip -n vpn-test link set left up
            ip -n peer link set right up

            ip -n vpn-test link add wg-test type wireguard
            ip -n peer link add wg-peer type wireguard
            wg genkey | ip netns exec vpn-test wg set wg-test private-key /dev/stdin listen-port 51820
            wg genkey | ip netns exec peer wg set wg-peer private-key /dev/stdin listen-port 51820
            localKey=$(ip netns exec vpn-test wg show wg-test public-key)
            peerKey=$(ip netns exec peer wg show wg-peer public-key)
            ip netns exec vpn-test wg set wg-test peer "$peerKey" allowed-ips 0.0.0.0/0,::/0 endpoint 198.18.0.2:51820
            ip netns exec peer wg set wg-peer peer "$localKey" allowed-ips 10.2.0.2/32,2001:db8::1/128 endpoint 198.18.0.1:51820
            ip -n vpn-test addr add 10.2.0.2/32 dev wg-test
            ip -n vpn-test addr add 2001:db8::1/128 dev wg-test nodad
            ip -n vpn-test link set wg-test up
            ip -n vpn-test route add default dev wg-test src 10.2.0.2
            ip -n vpn-test -6 route add default dev wg-test src 2001:db8::1
            ip -n vpn-test -6 route add fe80::53/128 dev wg-test src 2001:db8::1
            for addr in 203.0.113.2 10.2.0.1 172.16.0.1 192.168.0.1 169.254.1.1; do
              ip -n peer addr add "$addr/32" dev wg-peer
            done
            for addr in 2001:db8::2 fd00::53 fe80::53; do
              ip -n peer addr add "$addr/128" dev wg-peer nodad
            done
            ip -n peer link set wg-peer up
            ip -n peer route add 10.2.0.2/32 dev wg-peer
            ip -n peer -6 route add 2001:db8::1/128 dev wg-peer
          '';
          postStop = ''
            ip netns delete vpn-test
            ip netns delete peer
          '';
        };
        host-listener = fixture null "${python} ${network} serve host";
        peer-listener = fixture "peer" "${python} ${network} serve peer";
        shared-listener = fixture "vpn-test" "${python} ${network} serve shared";
        host-dns = fixture null (dnsServer "203.0.113.99" + " --bind-interfaces --listen-address=127.0.0.1");
        peer-dns = fixture "peer" (dnsServer "203.0.113.2");
      };
    };

    testScript = ''
      import json

      start_all()
      machine.wait_for_unit("multi-user.target")
      daemon = "fleetix-network-exec.service"
      isolate = "fleetix-netexec-isolate-test.service"
      machine.wait_for_unit(daemon)
      machine.wait_for_unit(isolate)
      machine.wait_until_succeeds("test -S ${socketPath}")
      runuser = "${pkgs.util-linux}/bin/runuser -u "
      operator = runuser + "operator -- "
      outsider = runuser + "outsider -- ${python} ${controller} "
      execute = operator + "${fleetixPackage}/bin/fleetix-network exec --profile test --timeout-secs 45 "
      marker = "/run/workload/proof"
      touch = "-- ${pkgs.coreutils}/bin/touch " + marker

      def unhealthy() -> None:
          status, out = machine.execute(execute + "--json-events " + touch)
          assert status != 0, out
          event = json.loads(out)
          assert event["type"] == "error" and event["code"] == "profile_unhealthy", event
          machine.succeed("test ! -e " + marker)
          machine.succeed("${python} ${network} host")

      with subtest("Private socket and independent peer credential check"):
          assert machine.succeed("stat -c '%U:%a' ${builtins.dirOf socketPath} ${socketPath}").splitlines() == ["operator:700", "operator:600"]
          machine.succeed(outsider + "denied")
          machine.succeed("setfacl -m u:outsider:x ${builtins.dirOf socketPath}", "setfacl -m u:outsider:rw ${socketPath}")
          try:
              machine.succeed(outsider + "unauthorized")
          finally:
              machine.succeed("setfacl -b ${socketPath} ${builtins.dirOf socketPath}")
          machine.succeed(outsider + "denied")

      with subtest("Remote proxy discovers the configured operator socket"):
          machine.succeed(operator + "${python} ${controller} proxy", timeout=15)

      with subtest("WireGuard TCP, UDP, profile DNS and UID-specific shared-service isolation"):
          machine.wait_until_succeeds("${python} ${network} host")
          machine.wait_until_succeeds("ip netns exec vpn-test " + operator + "${python} ${network} control")
          ino = machine.succeed("stat -Lc %i /run/netns/vpn-test").strip()
          out = machine.succeed(execute + "-- ${python} ${network} workload " + ino)
          assert "workload passed" in out, out
          machine.succeed("install -d -o fleetix-netexec /run/workload", execute + touch, "rm " + marker)

      for action in ("cancel", "disconnect"):
          with subtest(action + " reaps the entire process group"):
              invocation = "systemctl show -p InvocationID --value " + daemon
              before = machine.succeed(invocation)
              machine.succeed(operator + "${python} ${controller} " + action)
              machine.wait_until_succeeds("if pgrep -u fleetix-netexec; then false; else test $? -eq 1; fi", timeout=10)
              machine.succeed("systemctl is-active " + daemon)
              assert machine.succeed(invocation) == before, "daemon restarted instead of reaping workloads"

      with subtest("Missing table rejects before spawn; atomic reinstallation is repeatable"):
          machine.succeed("ip netns exec vpn-test nft delete table inet fleetix_netexec_isolation")
          unhealthy()
          machine.succeed("systemctl restart " + isolate, "systemctl restart " + isolate)
          machine.succeed(execute + touch, "rm " + marker)

      with subtest("Provider restart recreates the namespace and isolation"):
          machine.succeed("systemctl restart vpn-test.service")
          machine.wait_for_unit(isolate)
          machine.succeed(execute + touch, "rm " + marker)

      with subtest("Torn-down namespace never falls back to the host"):
          machine.succeed("systemctl stop vpn-test.service", "test ! -e /run/netns/vpn-test")
          machine.fail("systemctl is-active " + isolate)
          unhealthy()
    '';
  }
