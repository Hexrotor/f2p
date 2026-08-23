package client

import (
	"context"
	"crypto/rand"
	"encoding/base64"
	"fmt"
	"io"
	"log/slog"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/Hexrotor/f2p/internal/compress"
	"github.com/Hexrotor/f2p/internal/config"
	"github.com/Hexrotor/f2p/internal/holepunch"
	message "github.com/Hexrotor/f2p/internal/message"
	"github.com/Hexrotor/f2p/internal/version"
	"github.com/libp2p/go-libp2p"
	dht "github.com/libp2p/go-libp2p-kad-dht"
	"github.com/libp2p/go-libp2p/core/crypto"
	"github.com/libp2p/go-libp2p/core/host"
	"github.com/libp2p/go-libp2p/core/network"
	"github.com/libp2p/go-libp2p/core/peer"
	rcmgr "github.com/libp2p/go-libp2p/p2p/host/resource-manager"
	"github.com/libp2p/go-libp2p/p2p/net/connmgr"
	"github.com/libp2p/go-libp2p/p2p/net/swarm"
	noise "github.com/libp2p/go-libp2p/p2p/security/noise"
	tls "github.com/libp2p/go-libp2p/p2p/security/tls"
	"github.com/multiformats/go-multiaddr"
	"github.com/quic-go/quic-go"
)

type Client struct {
	config            *config.Config
	host              host.Host
	dht               *dht.IpfsDHT
	ctx               context.Context
	cancel            context.CancelFunc
	localServices     map[string]*config.LocalServiceConfig
	serverPeerID      peer.ID
	controlStream     network.Stream
	controlMessager   *message.Messager
	controlDispatcher *message.Dispatcher
	streamMutex       sync.RWMutex

	compMutex       sync.RWMutex
	serviceCompress map[string]bool

	startServicesOnce sync.Once

	backoffMu  sync.Mutex
	backoff    time.Duration
	backoffMax time.Duration

	// cached server auth password (memory only). Use hasCachedServerPassword to
	// distinguish between "not set" and an intentionally empty string.
	authMu                  sync.RWMutex
	cachedServerPassword    string
	hasCachedServerPassword bool

	// unified shutdown reason
	shutdownMu     sync.Mutex
	shutdownReason string
	stopping       atomic.Bool

	// Direct QUIC connection via hole punching (nil if using libp2p streams)
	directConn    *quic.Conn
	directMu      sync.RWMutex
	natInfo       *holepunch.NATInfo
	natDetected   bool
	quicCtrlClose io.Closer // QUIC control stream closer
}

func NewClient(cfg *config.Config) *Client {
	ctx, cancel := context.WithCancel(context.Background())

	localServices := make(map[string]*config.LocalServiceConfig)
	for i := range cfg.Client.Services {
		service := &cfg.Client.Services[i]
		localServices[service.Name] = service
	}

	return &Client{
		config:          cfg,
		ctx:             ctx,
		cancel:          cancel,
		localServices:   localServices,
		serviceCompress: make(map[string]bool),
		backoff:         1 * time.Second,
		backoffMax:      60 * time.Second,
	}
}

func (c *Client) Start() error {
	fmt.Println("Starting P2P Forward Client...")

	compress.ConfigureZstdParams(
		c.config.Common.ZstdLevel,
		c.config.Common.ZstdMinSizeB,
		c.config.Common.ZstdChunkSizeKB*1024,
	)

	var err error
	c.serverPeerID, err = peer.Decode(c.config.Client.ServerID)
	if err != nil {
		return fmt.Errorf("failed to decode server peer ID: %v", err)
	}

	privKey, err := c.generateClientKey()
	if err != nil {
		return fmt.Errorf("failed to generate client key: %v", err)
	}

	if c.config.Identity.PrivateKey == "" {
		privKeyBytes, err := crypto.MarshalPrivateKey(privKey)
		if err != nil {
			slog.Warn("Failed to marshal private key", "error", err)
		} else {
			c.config.Identity.PrivateKey = base64.StdEncoding.EncodeToString(privKeyBytes)

			peerID, err := peer.IDFromPrivateKey(privKey)
			if err != nil {
				slog.Warn("Failed to generate peer ID", "error", err)
			} else {
				c.config.Identity.PeerID = peerID.String()
			}
		}
	}

	var listenAddrs []multiaddr.Multiaddr
	for _, addrStr := range c.config.Common.Listen {
		addr, err := multiaddr.NewMultiaddr(addrStr)
		if err != nil {
			slog.Warn("Invalid listen address", "address", addrStr, "error", err)
			continue
		}
		listenAddrs = append(listenAddrs, addr)
	}

	opts := []libp2p.Option{
		libp2p.Identity(privKey),
		libp2p.ListenAddrs(listenAddrs...),
		libp2p.EnableHolePunching(),
		libp2p.EnableAutoNATv2(),
		libp2p.EnableNATService(),
		libp2p.UserAgent(version.UserAgent()),
		libp2p.NATPortMap(),
		libp2p.Security(noise.ID, noise.New),
		libp2p.Security(tls.ID, tls.New),
		libp2p.SwarmOpts(swarm.WithDialTimeout(5 * time.Second)),
	}

	// ConnManager: 控制空闲连接数量，超过 HighWater 时修剪最不活跃的连接
	cm, err := connmgr.NewConnManager(
		20, // LowWater: 保持至少 20 个连接
		40, // HighWater: 超过 40 个开始修剪
		connmgr.WithGracePeriod(time.Minute),
	)
	if err != nil {
		slog.Warn("Failed to create connection manager", "error", err)
	} else {
		opts = append(opts, libp2p.ConnectionManager(cm))
		slog.Info("Connection manager enabled", "low", 20, "high", 40)
	}

	// ResourceManager: 根据系统资源自动缩放连接数、流数、内存限制
	limiter := rcmgr.NewFixedLimiter(rcmgr.DefaultLimits.AutoScale())
	rm, err := rcmgr.NewResourceManager(limiter)
	if err != nil {
		slog.Warn("Failed to create resource manager", "error", err)
	} else {
		opts = append(opts, libp2p.ResourceManager(rm))
		slog.Info("Resource manager enabled (auto-scaled limits)")
	}

	c.host, err = libp2p.New(opts...)
	if err != nil {
		return fmt.Errorf("failed to create libp2p host: %v", err)
	}

	slog.Info("Client created", "id", c.host.ID())

	bootstrapPeers := dht.GetDefaultBootstrapPeerAddrInfos()

	c.dht, err = dht.New(c.host, dht.BootstrapPeers(bootstrapPeers...))
	if err != nil {
		return fmt.Errorf("failed to create DHT: %v", err)
	}

	slog.Info("Bootstrapping DHT")
	if err = c.dht.Bootstrap(c.ctx); err != nil {
		return fmt.Errorf("failed to bootstrap DHT: %v", err)
	}
	c.dht.RefreshRoutingTable()

	// Poll for routing table readiness with a tight interval and a bounded
	// timeout: Bootstrap() is a non-blocking kick-off, so the first check
	// would otherwise sleep 5s even when the table filled in 200ms.
	deadline := time.Now().Add(15 * time.Second)
	for len(c.dht.RoutingTable().ListPeers()) == 0 {
		if time.Now().After(deadline) {
			slog.Info("Timeout waiting for DHT routing table, continuing")
			break
		}
		time.Sleep(200 * time.Millisecond)
	}

	// Detect NAT type in background (non-blocking)
	go c.detectNATType()

	go c.startConnectionManager()
	return nil
}

// detectNATType runs STUN-based NAT detection and caches the result.
func (c *Client) detectNATType() {
	slog.Info("Detecting client NAT type...")

	stunServers := c.config.Common.StunServers
	if len(stunServers) == 0 {
		stunServers = holepunch.DefaultSTUNServers
	}

	natInfo, err := holepunch.DetectNAT(stunServers)
	if err != nil {
		slog.Warn("NAT detection failed", "error", err)
		return
	}

	c.directMu.Lock()
	c.natInfo = natInfo
	c.natDetected = true
	c.directMu.Unlock()

	slog.Info("Client NAT detected",
		"type", natInfo.Type,
		"public", fmt.Sprintf("%s:%d", natInfo.PublicIP, natInfo.PublicPort))
}

func (c *Client) startConnectionManager() {
	slog.Info("Starting connection manager")

	for {
		select {
		case <-c.ctx.Done():
			c.shutdownMu.Lock()
			if c.shutdownReason == "" {
				c.shutdownReason = "context cancelled"
			}
			c.shutdownMu.Unlock()
			return
		default:
			if err := c.connectToServer(c.serverPeerID); err != nil {
				select {
				case <-c.ctx.Done():
					return
				default:
				}

				slog.Error("Connection failed", "error", err, "server", c.serverPeerID.ShortString())
				interval := c.GetBackoff()
				slog.Info("Retrying connection", "interval", interval)

				select {
				case <-c.ctx.Done():
					return
				case <-time.After(interval):
					c.IncreaseBackoff()
					continue
				}
			}
			c.ResetBackoff()
			return
		}
	}
}

func (c *Client) Stop() error {
	c.shutdownMu.Lock()
	reason := c.shutdownReason
	c.shutdownMu.Unlock()

	if reason == "" {
		reason = "user requested stop"
	}
	fmt.Println()
	slog.Info("Stopping client", "reason", reason)

	c.streamMutex.RLock()
	controlStream := c.controlStream
	quicCtrl := c.quicCtrlClose
	c.streamMutex.RUnlock()

	c.stopping.Store(true)

	// Send shutdown notification via whichever control stream is active
	if controlStream != nil || quicCtrl != nil {
		if c.controlMessager != nil {
			_ = c.controlMessager.SendClientShutdownNotification()
			// small delay to allow message flush across multiplex/encryption layers
			time.Sleep(1 * time.Second)
		}
		if controlStream != nil {
			controlStream.Close()
		}
		if quicCtrl != nil {
			quicCtrl.Close()
		}
	}
	c.streamMutex.Lock()
	if c.controlDispatcher != nil {
		c.controlDispatcher.Close()
	}
	c.streamMutex.Unlock()

	c.cancel()

	// Close direct QUIC connection if active
	c.cleanupDirectConn("client shutdown")

	if c.dht != nil {
		c.dht.Close()
	}

	if c.host != nil {
		return c.host.Close()
	}

	return nil
}

func (c *Client) ResetBackoff() {
	c.backoffMu.Lock()
	c.backoff = 1 * time.Second
	c.backoffMu.Unlock()
}

func (c *Client) GetBackoff() time.Duration {
	c.backoffMu.Lock()
	defer c.backoffMu.Unlock()
	return c.backoff
}

func (c *Client) IncreaseBackoff() {
	c.backoffMu.Lock()
	next := time.Duration(float64(c.backoff) * 1.5)
	if next > c.backoffMax {
		next = c.backoffMax
	}
	c.backoff = next
	c.backoffMu.Unlock()
}

func (c *Client) Wait() {
	<-c.ctx.Done()
}

// setShutdownReason sets reason only once (first wins)
func (c *Client) setShutdownReason(r string) {
	c.shutdownMu.Lock()
	if c.shutdownReason == "" {
		c.shutdownReason = r
	}
	c.shutdownMu.Unlock()
}

// SetShutdownReason allows external packages (main) to assign a user-friendly exit reason.
func (c *Client) SetShutdownReason(r string) { c.setShutdownReason(r) }

func (c *Client) generateClientKey() (crypto.PrivKey, error) {
	if c.config.Identity.PrivateKey != "" {
		privKey, err := config.LoadPrivateKeyFromB64(c.config.Identity.PrivateKey)
		if err == nil {
			return privKey, nil
		}
		slog.Warn("Failed to load saved private key, generating new one", "error", err)
	}

	privKey, _, err := crypto.GenerateEd25519Key(rand.Reader)
	return privKey, err
}

func (c *Client) printClientInfo() {
	var output strings.Builder

	output.WriteString("\n" + strings.Repeat("=", 60) + "\n")
	output.WriteString("F2P Client Ready!\n")
	output.WriteString(strings.Repeat("=", 60) + "\n")

	output.WriteString(fmt.Sprintf("Connected to Server: %s\n", c.serverPeerID.ShortString()))

	output.WriteString("\nLocal Services:\n")
	for _, service := range c.localServices {
		serviceStatus := "Disabled"
		if service.Enabled {
			serviceStatus = "Enabled"
		}
		output.WriteString(fmt.Sprintf("   * %s - %s\n", service.Name, serviceStatus))

		if service.Enabled {
			protocolsStr := strings.Join(service.Protocol, ", ")
			output.WriteString(fmt.Sprintf("     ├─ Local: %s\n", service.Local))
			output.WriteString(fmt.Sprintf("     └─ Protocols: %s\n", protocolsStr))
		}
	}

	output.WriteString(strings.Repeat("=", 60) + "\n\n")

	fmt.Print(output.String())
}
