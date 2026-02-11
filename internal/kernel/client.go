package kernel

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sync"

	tea "github.com/charmbracelet/bubbletea"
)

// KernelMsg is delivered to Bubble Tea when the Python runtime sends a message.
type KernelMsg struct {
	Method string
	Params json.RawMessage
}

// KernelReadyMsg signals that the kernel has connected and sent its ready notification.
type KernelReadyMsg struct {
	Version string
	PID     int
}

// KernelErrorMsg signals a kernel-level error (not a cell execution error).
type KernelErrorMsg struct {
	Err error
}

func (e KernelErrorMsg) Error() string { return e.Err.Error() }

// KernelDisconnectMsg signals the kernel process has disconnected.
type KernelDisconnectMsg struct{}

// Client manages the Python runtime subprocess and IPC.
type Client struct {
	mu       sync.Mutex
	cmd      *exec.Cmd
	conn     net.Conn
	listener net.Listener
	reader   *MessageReader
	writer   *MessageWriter
	sockPath string
	status   KernelStatus
}

// NewClient creates a new kernel client (not yet started).
func NewClient() *Client {
	return &Client{status: StatusDisconnected}
}

// Status returns the current kernel status.
func (c *Client) Status() KernelStatus {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.status
}

// Start returns a tea.Cmd that spawns the Python runtime and waits for it to connect.
func (c *Client) Start() tea.Cmd {
	return func() tea.Msg {
		c.mu.Lock()
		c.status = StatusConnecting
		c.mu.Unlock()

		if err := c.spawn(); err != nil {
			c.mu.Lock()
			c.status = StatusDisconnected
			c.mu.Unlock()
			return KernelErrorMsg{Err: fmt.Errorf("spawn kernel: %w", err)}
		}

		// Wait for the "ready" message
		msg, err := c.reader.Read()
		if err != nil {
			c.mu.Lock()
			c.status = StatusDisconnected
			c.mu.Unlock()
			return KernelErrorMsg{Err: fmt.Errorf("waiting for ready: %w", err)}
		}

		if msg.Method != "ready" {
			c.mu.Lock()
			c.status = StatusDisconnected
			c.mu.Unlock()
			return KernelErrorMsg{Err: fmt.Errorf("expected ready, got %q", msg.Method)}
		}

		var params ReadyParams
		if err := json.Unmarshal(msg.Params, &params); err != nil {
			c.mu.Lock()
			c.status = StatusDisconnected
			c.mu.Unlock()
			return KernelErrorMsg{Err: fmt.Errorf("parse ready params: %w", err)}
		}

		c.mu.Lock()
		c.status = StatusReady
		c.mu.Unlock()

		return KernelReadyMsg{Version: params.Version, PID: params.PID}
	}
}

// WaitForMsg returns a tea.Cmd that blocks reading the next message from the kernel.
// Re-subscribe in Update after each KernelMsg to keep listening.
func (c *Client) WaitForMsg() tea.Cmd {
	return func() tea.Msg {
		c.mu.Lock()
		reader := c.reader
		c.mu.Unlock()

		if reader == nil {
			return KernelDisconnectMsg{}
		}

		msg, err := reader.Read()
		if err != nil {
			if err == io.EOF {
				return KernelDisconnectMsg{}
			}
			return KernelErrorMsg{Err: fmt.Errorf("read message: %w", err)}
		}

		// Track busy/idle status
		if msg.Method == "status" {
			var sp StatusParams
			if json.Unmarshal(msg.Params, &sp) == nil {
				c.mu.Lock()
				if sp.State == "busy" {
					c.status = StatusBusy
				} else {
					c.status = StatusReady
				}
				c.mu.Unlock()
			}
		}

		return KernelMsg{Method: msg.Method, Params: msg.Params}
	}
}

// Execute sends an execute request to the kernel.
func (c *Client) Execute(id, code string) error {
	c.mu.Lock()
	writer := c.writer
	status := c.status
	c.mu.Unlock()

	if writer == nil || status == StatusDisconnected {
		return fmt.Errorf("kernel not connected")
	}

	return writer.WriteNotification("execute", ExecuteParams{ID: id, Code: code})
}

// Interrupt sends an interrupt request to the kernel.
func (c *Client) Interrupt() error {
	c.mu.Lock()
	writer := c.writer
	c.mu.Unlock()

	if writer == nil {
		return fmt.Errorf("kernel not connected")
	}

	return writer.WriteNotification("interrupt", struct{}{})
}

// Shutdown sends a shutdown request and cleans up resources.
func (c *Client) Shutdown() {
	c.mu.Lock()
	defer c.mu.Unlock()

	if c.writer != nil {
		_ = c.writer.WriteNotification("shutdown", struct{}{})
	}
	if c.conn != nil {
		c.conn.Close()
	}
	if c.listener != nil {
		c.listener.Close()
	}
	if c.cmd != nil && c.cmd.Process != nil {
		_ = c.cmd.Wait()
	}
	if c.sockPath != "" {
		os.Remove(c.sockPath)
	}
	c.status = StatusDisconnected
}

func (c *Client) spawn() error {
	// Create temp socket path
	tmpDir, err := os.MkdirTemp("", "turbobook-*")
	if err != nil {
		return fmt.Errorf("create temp dir: %w", err)
	}
	sockPath := filepath.Join(tmpDir, "kernel.sock")

	// Listen on the socket
	listener, err := net.Listen("unix", sockPath)
	if err != nil {
		os.RemoveAll(tmpDir)
		return fmt.Errorf("listen: %w", err)
	}

	// Spawn the Python process
	cmd := exec.Command("python", "-m", "turbobook_runtime")
	cmd.Env = append(os.Environ(), "TB_SOCKET="+sockPath)
	cmd.Dir = findRuntimeDir()
	cmd.Stderr = os.Stderr

	if err := cmd.Start(); err != nil {
		listener.Close()
		os.RemoveAll(tmpDir)
		return fmt.Errorf("start python: %w", err)
	}

	// Accept the connection from Python
	conn, err := listener.Accept()
	if err != nil {
		cmd.Process.Kill()
		listener.Close()
		os.RemoveAll(tmpDir)
		return fmt.Errorf("accept: %w", err)
	}

	c.mu.Lock()
	c.cmd = cmd
	c.conn = conn
	c.listener = listener
	c.sockPath = sockPath
	c.reader = NewMessageReader(conn)
	c.writer = NewMessageWriter(conn)
	c.mu.Unlock()

	return nil
}

// findRuntimeDir locates the Python runtime directory relative to the executable.
func findRuntimeDir() string {
	// Try relative to executable first
	exe, err := os.Executable()
	if err == nil {
		dir := filepath.Join(filepath.Dir(exe), "runtime")
		if info, err := os.Stat(dir); err == nil && info.IsDir() {
			return dir
		}
	}
	// Try current working directory
	cwd, err := os.Getwd()
	if err == nil {
		dir := filepath.Join(cwd, "runtime")
		if info, err := os.Stat(dir); err == nil && info.IsDir() {
			return dir
		}
	}
	return "runtime"
}
