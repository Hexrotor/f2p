package holepunch

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"fmt"
	"log/slog"
	"net"
	"time"

	"github.com/Hexrotor/f2p/internal/version"
	"github.com/libp2p/go-libp2p/core/host"
	"github.com/libp2p/go-libp2p/core/network"
	"github.com/libp2p/go-libp2p/core/peer"
	"github.com/libp2p/go-libp2p/core/protocol"
)

// SignalingStreamTimeout bounds the whole signaling exchange. It rides a
// relay circuit (128KB/2min budget); the messages are ~30 bytes, so the
// budget is not the constraint — a stuck stream is.
const SignalingStreamTimeout = 30 * time.Second

// ClientSignaling initiates hole punch signaling with the server over a
// libp2p stream (relay-capable). The Symmetric side pre-creates its socket
// array and passes its fresh STUN base so the server can aim at the window;
// the Cone side passes nil and learns the server's window from the reply.
// Returns the server's NAT info, session token, punch method, TID, and the
// server's socket-array window (nil when unknown).
func ClientSignaling(ctx context.Context, h host.Host, serverID peer.ID, myNAT *NATInfo, myWindow *PortWindow, baseProtocol string) (*NATInfo, []byte, PunchMethod, uint32, *PortWindow, error) {
	ctx = network.WithAllowLimitedConn(ctx, "f2p-holepunch")
	stream, err := h.NewStream(ctx, serverID, protocol.ID(version.SignalingProtocol(baseProtocol)))
	if err != nil {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("open signaling stream: %w", err)
	}
	defer stream.Close()
	setDeadline(stream, SignalingStreamTimeout)

	// Generate TID
	tidBytes := make([]byte, 4)
	if _, err := rand.Read(tidBytes); err != nil {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("generate tid: %w", err)
	}
	tid := binary.BigEndian.Uint32(tidBytes)

	// Send our NAT info + window (binary, tiny on the relay budget)
	var base, count int
	if myWindow != nil {
		base, count = myWindow.Base, myWindow.Count
	}
	if err := writeSigMsg1(stream, myNAT.Type, myNAT.PublicIP, myNAT.PublicPort, base, count, tid); err != nil {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("send NAT info: %w", err)
	}
	slog.Info("Sent NAT info to server", "type", myNAT.Type, "public", fmt.Sprintf("%s:%d", myNAT.PublicIP, myNAT.PublicPort), "window", myWindow)

	// Read server's reply (NAT info + window + method + token)
	serverType, serverIP, serverPort, serverBase, serverCount, method, token, errFlag, err := readSigMsg2(stream)
	if err != nil {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("read server reply: %w", err)
	}
	if errFlag {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("server error")
	}
	serverNAT := &NATInfo{Type: serverType, PublicIP: serverIP, PublicPort: serverPort}
	var serverWindow *PortWindow
	if serverBase > 0 && serverCount > 0 {
		serverWindow = &PortWindow{Base: serverBase, Count: serverCount}
	}
	slog.Info("Received server NAT info",
		"type", serverNAT.Type,
		"public", fmt.Sprintf("%s:%d", serverNAT.PublicIP, serverNAT.PublicPort),
		"method", method,
		"window", serverWindow)

	// Wait for server's "ready" signal (server has started its punch goroutine)
	readyErr, readyCode, err := readSigMsg3(stream)
	if err != nil {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("read ready signal: %w", err)
	}
	if readyErr {
		return nil, nil, PunchNone, 0, nil, fmt.Errorf("server not ready (error code %d)", readyCode)
	}

	return serverNAT, token, method, tid, serverWindow, nil
}

// ServerSignalingHandler handles an incoming signaling stream from a client.
// cachedNATType/cachedNATInfo describe the server's NAT; stunServer is used
// to create a fresh punch socket for Cone servers and a socket array for
// Symmetric servers. onPunchReady is called after the server has sent its
// reply but before sending "ready"; the caller starts punch + QUIC
// goroutines there. Arguments: punchSock (nil for Sym server), socketArr
// (nil for Cone server — the pre-created array whose base was signaled),
// server's NATInfo, client's NATInfo, client's window (nil when Hard
// Symmetric), method, tid.
func ServerSignalingHandler(
	stream network.Stream,
	cachedNATType NATType,
	cachedNATInfo *NATInfo,
	stunServer string,
	sessionToken []byte,
	onPunchReady func(punchSock *net.UDPConn, socketArr *UDPSocketArray, myNAT *NATInfo, clientNAT *NATInfo, clientWindow *PortWindow, method PunchMethod, tid uint32) error,
) error {
	defer stream.Close()
	// Bound the whole exchange on the server side too: a stalled client
	// stream would otherwise pin this goroutine and its sockets forever.
	setDeadline(stream, SignalingStreamTimeout)

	// Read client's NAT info + window
	clientType, clientIP, clientPort, clientBase, clientCount, tid, err := readSigMsg1(stream)
	if err != nil {
		return fmt.Errorf("read client NAT info: %w", err)
	}
	clientNAT := &NATInfo{Type: clientType, PublicIP: clientIP, PublicPort: clientPort}
	var clientWindow *PortWindow
	if clientBase > 0 && clientCount > 0 {
		clientWindow = &PortWindow{Base: clientBase, Count: clientCount}
	}
	slog.Info("Received client NAT info",
		"type", clientNAT.Type,
		"public", fmt.Sprintf("%s:%d", clientNAT.PublicIP, clientNAT.PublicPort),
		"window", clientWindow,
		"tid", tid)

	// Determine punch method
	method := DeterminePunchMethod(clientNAT.Type, cachedNATType)
	if method == PunchNone {
		_ = writeSigMsg2(stream, cachedNATType, cachedNATInfo.PublicIP, cachedNATInfo.PublicPort, 0, 0, method, nil, true)
		return fmt.Errorf("no viable punch method: client=%s server=%s", clientNAT.Type, cachedNATType)
	}

	// Create punch socket / socket array and determine the server's NATInfo
	// for this session. Cone server: dedicated socket + STUN. Sym server:
	// pre-create the socket array so its fresh base can be signaled.
	var punchSock *net.UDPConn
	var socketArr *UDPSocketArray
	var myNAT *NATInfo
	var serverWindow *PortWindow

	if cachedNATType.IsCone() || cachedNATType == NATOpen {
		punchSock, myNAT, err = CreatePunchSocket(stunServer)
		if err != nil {
			_ = writeSigMsg2(stream, cachedNATType, cachedNATInfo.PublicIP, cachedNATInfo.PublicPort, 0, 0, method, nil, true)
			return fmt.Errorf("create punch socket: %w", err)
		}
		myNAT.Type = cachedNATType
		slog.Info("Created punch socket", "public", fmt.Sprintf("%s:%d", myNAT.PublicIP, myNAT.PublicPort))
	} else {
		myNAT = &NATInfo{
			Type:       cachedNATType,
			PublicIP:   cachedNATInfo.PublicIP,
			PublicPort: cachedNATInfo.PublicPort,
		}
		// Easy Symmetric server: pre-create the socket array so its fresh
		// base can be signaled — the client aims at this window and hits on
		// the first pass (Easy mappings are consecutive). Hard Symmetric
		// mappings are random; no window exists, so the client must scan
		// the full port space.
		if cachedNATType.IsEasySymmetric() {
			arr, window, err := CreateSocketArrayWithBase(BothEasySymSocketCount, stunServer)
			if err != nil {
				// No window: the client scans the full port space.
				slog.Warn("Failed to create punch socket array, signaling without window", "error", err)
			} else {
				socketArr = arr
				serverWindow = window
				slog.Info("Created punch socket array", "window", window)
			}
		}
	}

	// Send our NAT info + method + session token
	base, count := 0, 0
	if serverWindow != nil {
		base, count = serverWindow.Base, serverWindow.Count
	}
	if err := writeSigMsg2(stream, myNAT.Type, myNAT.PublicIP, myNAT.PublicPort, base, count, method, sessionToken, false); err != nil {
		if punchSock != nil {
			punchSock.Close()
		}
		if socketArr != nil {
			socketArr.Close()
		}
		return fmt.Errorf("send NAT info: %w", err)
	}

	// Let caller prepare (start punch + QUIC goroutines)
	if err := onPunchReady(punchSock, socketArr, myNAT, clientNAT, clientWindow, method, tid); err != nil {
		_ = writeSigMsg3(stream, true, sigErrPunch)
		if punchSock != nil {
			punchSock.Close()
		}
		if socketArr != nil {
			socketArr.Close()
		}
		return fmt.Errorf("onPunchReady: %w", err)
	}

	// Signal ready to client
	if err := writeSigMsg3(stream, false, sigErrNone); err != nil {
		return fmt.Errorf("send ready: %w", err)
	}

	slog.Info("Signaling complete, punch started", "method", method, "tid", tid)
	return nil
}
