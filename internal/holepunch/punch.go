package holepunch

import (
	"crypto/rand"
	"fmt"
	"log/slog"
	"math/big"
	"net"
	"time"
)

// UDPSocketArray manages multiple UDP sockets for hole punching.
type UDPSocketArray struct {
	sockets []*net.UDPConn
}

// NewUDPSocketArray creates n UDP sockets bound to random ports.
func NewUDPSocketArray(n int) (*UDPSocketArray, error) {
	arr := &UDPSocketArray{
		sockets: make([]*net.UDPConn, 0, n),
	}
	for i := 0; i < n; i++ {
		conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4zero, Port: 0})
		if err != nil {
			arr.Close()
			return nil, fmt.Errorf("listen socket %d: %w", i, err)
		}
		arr.sockets = append(arr.sockets, conn)
	}
	return arr, nil
}

// SendAll sends data from all sockets to the given address.
func (a *UDPSocketArray) SendAll(data []byte, addr *net.UDPAddr) error {
	for _, sock := range a.sockets {
		sock.SetWriteDeadline(time.Now().Add(1 * time.Second))
		if _, err := sock.WriteTo(data, addr); err != nil {
			slog.Debug("punch send error", "local", sock.LocalAddr(), "remote", addr, "error", err)
		}
	}
	return nil
}

// Close closes all sockets.
func (a *UDPSocketArray) Close() {
	for _, s := range a.sockets {
		s.Close()
	}
}

// PunchSymToCone performs the birthday attack from the Symmetric side toward a
// Cone peer, using the pre-created socket array (whose fresh base was signaled
// to the peer, letting it aim at the window).
//
// Flow:
//  1. Sym side sends from all its sockets to the Cone peer's known public port
//  2. Cone side sends to the Sym side's socket window (or scans ports for Hard)
//  3. Any socket that receives the Cone peer's packet → punched
func punchSymToCone(arr *UDPSocketArray, serverAddr *net.UDPAddr, tid uint32) (*PunchedSocket, error) {
	slog.Info("Starting SymToCone punch (birthday attack)", "server", serverAddr, "sockets", SymToConeSocketCount)

	// The array is normally pre-created by the caller so its fresh base can
	// be signaled to the Cone peer. Hard Symmetric callers have no window to
	// signal, so they pass nil — self-create the array (the Cone peer will
	// scan the full port space, which is the only option for random
	// mappings).
	selfCreated := false
	if arr == nil {
		var err error
		arr, err = NewUDPSocketArray(SymToConeSocketCount)
		if err != nil {
			return nil, fmt.Errorf("create socket array: %w", err)
		}
		selfCreated = true
	}

	pkt := MakePunchPacket(tid)
	deadline := time.Now().Add(PunchTimeout)

	// Start persistent listener goroutines for all sockets
	type punchedResult struct {
		conn       *net.UDPConn
		remoteAddr *net.UDPAddr
	}
	resultCh := make(chan punchedResult, 1)
	stopListening := make(chan struct{})

	for _, sock := range arr.sockets {
		go func(s *net.UDPConn) {
			buf := make([]byte, 256)
			for {
				select {
				case <-stopListening:
					return
				default:
				}
				s.SetReadDeadline(time.Now().Add(1 * time.Second))
				n, raddr, err := s.ReadFromUDP(buf)
				if err != nil {
					continue
				}
				if rxTID, ok := ParsePunchPacket(buf[:n]); ok && rxTID == tid {
					select {
					case resultCh <- punchedResult{conn: s, remoteAddr: raddr}:
					default:
					}
					return
				}
			}
		}(sock)
	}

	for round := 0; round < PunchMaxRounds && time.Now().Before(deadline); round++ {
		slog.Debug("Punch round", "round", round+1)

		roundEnd := time.Now().Add(PunchRoundDuration)
		for time.Now().Before(roundEnd) && time.Now().Before(deadline) {
			arr.SendAll(pkt, serverAddr)

			select {
			case r := <-resultCh:
				close(stopListening)
				closeSockets(arr.sockets, r.conn)
				slog.Info("Punch succeeded (SymToCone)", "local", r.conn.LocalAddr(), "remote", r.remoteAddr)
				return &PunchedSocket{
					Conn:       r.conn,
					LocalAddr:  r.conn.LocalAddr().(*net.UDPAddr),
					RemoteAddr: r.remoteAddr,
				}, nil
			case <-time.After(PunchSendInterval):
			}
		}
	}

	close(stopListening)
	if selfCreated {
		arr.Close()
	}
	return nil, fmt.Errorf("punch timeout after %v", PunchTimeout)
}

// PunchConeToSym is the server (Cone) side of SymToCone.
// It sends packets to the client's socket window (Easy Symmetric) or to
// random ports on the client's public IP (Hard Symmetric). After detecting a
// client packet, it sends confirmation packets back to the client's confirmed
// address so the Sym side can also detect the punch.
//
// serverSocket is the server's dedicated punch socket (fixed mapped port).
func punchConeToSym(serverSocket *net.UDPConn, clientIP net.IP, tid uint32, peerWindow *PortWindow) (*PunchedSocket, error) {
	slog.Info("Starting ConeToSym punch (server side)", "client_ip", clientIP, "window", peerWindow)

	pkt := MakePunchPacket(tid)
	deadline := time.Now().Add(PunchTimeout)
	var shuffledPorts []int
	portIdx := 0

	// Listen for incoming punch packets in background
	type recvResult struct {
		remoteAddr *net.UDPAddr
	}
	recvCh := make(chan recvResult, 1)

	go func() {
		buf := make([]byte, 256)
		for time.Now().Before(deadline) {
			serverSocket.SetReadDeadline(time.Now().Add(500 * time.Millisecond))
			n, raddr, err := serverSocket.ReadFromUDP(buf)
			if err != nil {
				continue
			}
			if rxTID, ok := ParsePunchPacket(buf[:n]); ok && rxTID == tid {
				select {
				case recvCh <- recvResult{remoteAddr: raddr}:
				default:
				}
				return
			}
		}
	}()

	// confirmAndReturn sends confirmation packets to the Sym side so it can
	// also detect the punch, then returns the PunchedSocket.
	confirmAndReturn := func(remoteAddr *net.UDPAddr) (*PunchedSocket, error) {
		slog.Info("Punch succeeded (ConeToSym server), sending confirmations", "remote", remoteAddr)
		confirmEnd := time.Now().Add(PunchConfirmDuration)
		for time.Now().Before(confirmEnd) {
			serverSocket.SetWriteDeadline(time.Now().Add(1 * time.Second))
			serverSocket.WriteTo(pkt, remoteAddr)
			time.Sleep(PunchConfirmInterval)
		}
		return &PunchedSocket{
			Conn:       serverSocket,
			LocalAddr:  serverSocket.LocalAddr().(*net.UDPAddr),
			RemoteAddr: remoteAddr,
		}, nil
	}

	// Aim at the peer's window when known; otherwise fall back to the full
	// port space (Hard Symmetric — random ports, no window to aim at).
	if peerWindow != nil && peerWindow.Count > 0 {
		// Consecutive window, send in order (no shuffle needed).
		shuffledPorts = make([]int, peerWindow.Count)
		for i := range shuffledPorts {
			shuffledPorts[i] = peerWindow.Base + i
		}
	} else {
		shuffledPorts = generateShuffledPorts()
	}

	for round := 0; round < PunchMaxRounds && time.Now().Before(deadline); round++ {
		packetsThisRound := randomInt(BirthdayMinPackets, BirthdayMaxPackets)
		slog.Debug("Server punch round", "round", round+1, "packets", packetsThisRound)

		for i := 0; i < packetsThisRound && time.Now().Before(deadline); i++ {
			if portIdx >= len(shuffledPorts) {
				portIdx = 0
			}
			dstAddr := &net.UDPAddr{IP: clientIP, Port: shuffledPorts[portIdx]}
			portIdx++

			serverSocket.SetWriteDeadline(time.Now().Add(1 * time.Second))
			serverSocket.WriteTo(pkt, dstAddr)

			if i%100 == 99 {
				select {
				case r := <-recvCh:
					return confirmAndReturn(r.remoteAddr)
				default:
				}
			}
		}

		select {
		case r := <-recvCh:
			return confirmAndReturn(r.remoteAddr)
		case <-time.After(1 * time.Second):
		}
	}

	return nil, fmt.Errorf("server punch timeout")
}

// PunchBothEasySym performs window-based punching for two Easy Symmetric NATs.
// Both sides use their pre-created socket arrays and aim at the peer's fresh
// window (exchanged via signaling), so the punch succeeds as soon as the
// peer's sockets are mapped — no single-point prediction, no wasted sockets.
func punchBothEasySym(
	arr *UDPSocketArray,
	peerAddr *net.UDPAddr,
	peerIncremental bool,
	tid uint32,
	peerWindow *PortWindow,
) (*PunchedSocket, error) {
	slog.Info("Starting BothEasySym punch", "peer", peerAddr, "peer_window", peerWindow)
	if arr == nil {
		return nil, fmt.Errorf("BothEasySym requires a pre-created socket array")
	}

	// Aim at the peer's window when known; fall back to single-point
	// prediction around its advertised port.
	var targetPorts []int
	if peerWindow != nil && peerWindow.Count > 0 {
		targetPorts = make([]int, peerWindow.Count)
		for i := range targetPorts {
			targetPorts[i] = peerWindow.Base + i
		}
	} else {
		predictedPeerPort := peerAddr.Port
		if peerIncremental {
			predictedPeerPort += EasySymPortOffset
		} else {
			predictedPeerPort -= EasySymPortOffset
		}
		targetPorts = []int{predictedPeerPort}
	}

	pkt := MakePunchPacket(tid)
	deadline := time.Now().Add(PunchTimeout)

	// Start persistent listener goroutines
	type punchedResult struct {
		conn       *net.UDPConn
		remoteAddr *net.UDPAddr
	}
	resultCh := make(chan punchedResult, 1)
	stopListening := make(chan struct{})

	for _, sock := range arr.sockets {
		go func(s *net.UDPConn) {
			buf := make([]byte, 256)
			for {
				select {
				case <-stopListening:
					return
				default:
				}
				s.SetReadDeadline(time.Now().Add(1 * time.Second))
				n, raddr, err := s.ReadFromUDP(buf)
				if err != nil {
					continue
				}
				if rxTID, ok := ParsePunchPacket(buf[:n]); ok && rxTID == tid {
					select {
					case resultCh <- punchedResult{conn: s, remoteAddr: raddr}:
					default:
					}
					return
				}
			}
		}(sock)
	}

	for time.Now().Before(deadline) {
		// Send to the whole target window (or the single predicted port).
		for _, port := range targetPorts {
			dst := &net.UDPAddr{IP: peerAddr.IP, Port: port}
			arr.SendAll(pkt, dst)
		}

		select {
		case r := <-resultCh:
			close(stopListening)
			closeSockets(arr.sockets, r.conn)
			slog.Info("Punch succeeded (BothEasySym)", "local", r.conn.LocalAddr(), "remote", r.remoteAddr)
			return &PunchedSocket{
				Conn:       r.conn,
				LocalAddr:  r.conn.LocalAddr().(*net.UDPAddr),
				RemoteAddr: r.remoteAddr,
			}, nil
		case <-time.After(PunchSendInterval):
		}
	}

	close(stopListening)
	return nil, fmt.Errorf("both easy sym punch timeout")
}

// generateShuffledPorts returns a shuffled slice of ports 1-65535.
func generateShuffledPorts() []int {
	ports := make([]int, 65535)
	for i := range ports {
		ports[i] = i + 1
	}
	// Fisher-Yates shuffle
	for i := len(ports) - 1; i > 0; i-- {
		j := randomInt(0, i+1)
		ports[i], ports[j] = ports[j], ports[i]
	}
	return ports
}

func randomInt(min, max int) int {
	n, _ := rand.Int(rand.Reader, big.NewInt(int64(max-min)))
	return int(n.Int64()) + min
}

func closeSockets(sockets []*net.UDPConn, keep *net.UDPConn) {
	for _, s := range sockets {
		if s != keep {
			s.Close()
		}
	}
}

// PunchConeToCone performs a simple punch between two Cone NATs.
// Both sides know each other's stable public address.
func punchConeToCone(mySocket *net.UDPConn, peerAddr *net.UDPAddr, tid uint32) (*PunchedSocket, error) {
	slog.Info("Starting ConeToCone punch", "peer", peerAddr)

	pkt := MakePunchPacket(tid)
	deadline := time.Now().Add(PunchTimeout)

	// Listen in background
	type recvResult struct {
		remoteAddr *net.UDPAddr
	}
	recvCh := make(chan recvResult, 1)

	go func() {
		buf := make([]byte, 256)
		for time.Now().Before(deadline) {
			mySocket.SetReadDeadline(time.Now().Add(500 * time.Millisecond))
			n, raddr, err := mySocket.ReadFromUDP(buf)
			if err != nil {
				continue
			}
			if rxTID, ok := ParsePunchPacket(buf[:n]); ok && rxTID == tid {
				select {
				case recvCh <- recvResult{remoteAddr: raddr}:
				default:
				}
				return
			}
		}
	}()

	// Send periodically
	for time.Now().Before(deadline) {
		mySocket.SetWriteDeadline(time.Now().Add(1 * time.Second))
		mySocket.WriteTo(pkt, peerAddr)

		select {
		case r := <-recvCh:
			slog.Info("Punch succeeded (ConeToCone)", "remote", r.remoteAddr)
			return &PunchedSocket{
				Conn:       mySocket,
				LocalAddr:  mySocket.LocalAddr().(*net.UDPAddr),
				RemoteAddr: r.remoteAddr,
			}, nil
		case <-time.After(PunchSendInterval):
		}
	}

	return nil, fmt.Errorf("cone-to-cone punch timeout")
}

// CreatePunchSocket creates a UDP socket and discovers its public mapping via STUN.
func CreatePunchSocket(stunServer string) (*net.UDPConn, *NATInfo, error) {
	conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4zero, Port: 0})
	if err != nil {
		return nil, nil, fmt.Errorf("listen: %w", err)
	}
	mapped, err := stunQuery(conn, stunServer)
	if err != nil {
		conn.Close()
		return nil, nil, fmt.Errorf("STUN query: %w", err)
	}
	return conn, &NATInfo{
		PublicIP:   mapped.IP.String(),
		PublicPort: mapped.Port,
	}, nil
}

// ExecutePunch runs the appropriate punch strategy based on method and NAT types.
// punchSock is the Cone side's dedicated socket (may be nil for Sym-side callers);
// peerWindow is the peer's socket-array window from signaling (nil when unknown);
// myArr is the pre-created socket array (Sym side, whose base was signaled to the
// peer); nil when we are the Cone side.
func ExecutePunch(
	myNAT *NATInfo,
	peerNAT *NATInfo,
	method PunchMethod,
	tid uint32,
	punchSock *net.UDPConn,
	peerWindow *PortWindow,
	myArr *UDPSocketArray,
) (*PunchedSocket, error) {
	peerAddr := &net.UDPAddr{
		IP:   net.ParseIP(peerNAT.PublicIP),
		Port: peerNAT.PublicPort,
	}

	switch method {
	case PunchConeToCone:
		if punchSock == nil {
			return nil, fmt.Errorf("ConeToCone requires a punch socket")
		}
		return punchConeToCone(punchSock, peerAddr, tid)

	case PunchSymToCone:
		if myNAT.Type.IsSymmetric() {
			// I am Symmetric, peer is Cone → birthday attack from my side,
			// using my pre-created socket array.
			return punchSymToCone(myArr, peerAddr, tid)
		}
		// I am Cone, peer is Symmetric → send to the peer's socket window
		// when known (Easy), else random ports on the peer's IP (Hard).
		if punchSock == nil {
			return nil, fmt.Errorf("ConeToSym requires a punch socket")
		}
		return punchConeToSym(punchSock, net.ParseIP(peerNAT.PublicIP), tid, peerWindow)

	case PunchEasySymToEasySym:
		// Both Easy Symmetric: use my pre-created array, aim at the peer's window.
		return punchBothEasySym(
			myArr,
			peerAddr,
			peerNAT.Type == NATSymmetricEasyInc,
			tid,
			peerWindow,
		)

	default:
		return nil, fmt.Errorf("unsupported punch method: %d", method)
	}
}
