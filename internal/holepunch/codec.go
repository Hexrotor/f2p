package holepunch

import (
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"time"
)

// Binary signaling codec. The signaling channel rides a relay circuit, which
// public relays cap at 128KB per direction per 2min (circuitv2 RelayLimit) —
// every byte counts, so the messages are fixed-size binary, not JSON.
//
// Wire layout (all big-endian):
//
//	msg1 (client → server):
//	  byte  0    : msg type 1
//	  byte  1    : client NAT type
//	  bytes 2-5  : client public IP (IPv4)
//	  bytes 6-7  : client public port
//	  bytes 8-9  : client window base (0 = none)
//	  bytes 10-11: client window count (0 = none)
//	  bytes 12-15: TID
//
//	msg2 (server → client):
//	  byte  0    : msg type 2
//	  byte  1    : server NAT type
//	  bytes 2-5  : server public IP
//	  bytes 6-7  : server public port
//	  bytes 8-9  : server window base
//	  bytes 10-11: server window count
//	  byte  12   : method
//	  bytes 13-28: session token (16 bytes)
//	  byte  29   : error flag
//
//	msg3 (server → client):
//	  byte  0    : msg type 3 (punch ready)
//	  byte  1    : error flag
//	  byte  2    : error code (0 = none; only meaningful when error flag set)
//
// Type byte = message kind. Version isolation is handled by the protocol
// ID (f2p-forward/<version>), not by a codec version byte.

const (
	sigTypeNATInfo     = 1 // client → server: my NAT + window + TID
	sigTypeServerReply = 2 // server → client: my NAT + window + method + token
	sigTypePunchReady  = 3 // server → client: punch goroutine started
	sigMsg1Len         = 16
	sigMsg2Len         = 30
	sigMsg3Len         = 3
	sigSessionTokenLen = 16

	// maxSigWindowCount caps the peer-advertised window on parse: a
	// malicious peer could otherwise declare a 65535-port window and amplify
	// our per-round send volume.
	maxSigWindowCount = 4096

	// sigErr* are the msg3 error codes (see wire layout).
	sigErrNone    = 0
	sigErrPunch   = 1 // server failed to start the punch goroutine
	sigErrTimeout = 2 // server timed out waiting for the client
)

// encodeIP4 packs an IPv4 address into 4 bytes; non-IPv4 falls back to zeros.
func encodeIP4(ipStr string) [4]byte {
	var out [4]byte
	ip := net.ParseIP(ipStr).To4()
	if ip != nil {
		copy(out[:], ip)
	}
	return out
}

// decodeIP4 unpacks 4 bytes into an IPv4 string.
func decodeIP4(b [4]byte) string {
	return net.IPv4(b[0], b[1], b[2], b[3]).String()
}

// writeSigMsg1 encodes msg1.
func writeSigMsg1(w io.Writer, natType NATType, pubIP string, pubPort, base, count int, tid uint32) error {
	buf := make([]byte, sigMsg1Len)
	buf[0] = sigTypeNATInfo
	buf[1] = byte(natType)
	ip4 := encodeIP4(pubIP)
	copy(buf[2:6], ip4[:])
	binary.BigEndian.PutUint16(buf[6:8], uint16(pubPort))
	binary.BigEndian.PutUint16(buf[8:10], uint16(base))
	binary.BigEndian.PutUint16(buf[10:12], uint16(count))
	binary.BigEndian.PutUint32(buf[12:16], tid)
	_, err := w.Write(buf)
	return err
}

// readSigMsg1 decodes msg1.
func readSigMsg1(r io.Reader) (natType NATType, pubIP string, pubPort, base, count int, tid uint32, err error) {
	buf := make([]byte, sigMsg1Len)
	if _, err = io.ReadFull(r, buf); err != nil {
		return
	}
	if buf[0] != sigTypeNATInfo {
		err = fmt.Errorf("bad msg type %d", buf[0])
		return
	}
	natType = NATType(buf[1])
	var ip4 [4]byte
	copy(ip4[:], buf[2:6])
	pubIP = decodeIP4(ip4)
	pubPort = int(binary.BigEndian.Uint16(buf[6:8]))
	base = int(binary.BigEndian.Uint16(buf[8:10]))
	count = int(binary.BigEndian.Uint16(buf[10:12]))
	if count > maxSigWindowCount {
		count = maxSigWindowCount
	}
	tid = binary.BigEndian.Uint32(buf[12:16])
	return
}

// writeSigMsg2 encodes msg2.
func writeSigMsg2(w io.Writer, natType NATType, pubIP string, pubPort, base, count int, method PunchMethod, token []byte, errFlag bool) error {
	buf := make([]byte, sigMsg2Len)
	buf[0] = sigTypeServerReply
	buf[1] = byte(natType)
	ip4 := encodeIP4(pubIP)
	copy(buf[2:6], ip4[:])
	binary.BigEndian.PutUint16(buf[6:8], uint16(pubPort))
	binary.BigEndian.PutUint16(buf[8:10], uint16(base))
	binary.BigEndian.PutUint16(buf[10:12], uint16(count))
	buf[12] = byte(method)
	if len(token) > sigSessionTokenLen {
		token = token[:sigSessionTokenLen]
	}
	copy(buf[13:29], token)
	if errFlag {
		buf[29] = 1
	}
	_, err := w.Write(buf)
	return err
}

// readSigMsg2 decodes msg2.
func readSigMsg2(r io.Reader) (natType NATType, pubIP string, pubPort, base, count int, method PunchMethod, token []byte, errFlag bool, err error) {
	buf := make([]byte, sigMsg2Len)
	if _, err = io.ReadFull(r, buf); err != nil {
		return
	}
	if buf[0] != sigTypeServerReply {
		err = fmt.Errorf("bad msg type %d", buf[0])
		return
	}
	natType = NATType(buf[1])
	var ip4 [4]byte
	copy(ip4[:], buf[2:6])
	pubIP = decodeIP4(ip4)
	pubPort = int(binary.BigEndian.Uint16(buf[6:8]))
	base = int(binary.BigEndian.Uint16(buf[8:10]))
	count = int(binary.BigEndian.Uint16(buf[10:12]))
	if count > maxSigWindowCount {
		count = maxSigWindowCount
	}
	method = PunchMethod(buf[12])
	token = append([]byte(nil), buf[13:29]...)
	errFlag = buf[29] == 1
	return
}

// writeSigMsg3 encodes msg3 (punch ready). errCode is only sent when the
// error flag is set; otherwise it is zero.
func writeSigMsg3(w io.Writer, errFlag bool, errCode byte) error {
	buf := []byte{sigTypePunchReady, 0, 0}
	if errFlag {
		buf[1] = 1
		buf[2] = errCode
	}
	_, err := w.Write(buf)
	return err
}

// readSigMsg3 decodes msg3.
func readSigMsg3(r io.Reader) (errFlag bool, errCode byte, err error) {
	buf := make([]byte, sigMsg3Len)
	if _, err = io.ReadFull(r, buf); err != nil {
		return
	}
	if buf[0] != sigTypePunchReady {
		err = fmt.Errorf("bad msg type %d", buf[0])
		return
	}
	errFlag = buf[1] == 1
	errCode = buf[2]
	return
}

// io timeout helper: set a deadline on any net.Conn/stream before signaling.
func setDeadline(rw interface{ SetDeadline(time.Time) error }, d time.Duration) {
	_ = rw.SetDeadline(time.Now().Add(d))
}
