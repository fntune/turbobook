package kernel

import "encoding/json"

// KernelStatus represents the lifecycle state of the Python runtime.
type KernelStatus string

const (
	StatusDisconnected KernelStatus = "disconnected"
	StatusConnecting   KernelStatus = "connecting"
	StatusReady        KernelStatus = "ready"
	StatusBusy         KernelStatus = "busy"
)

// Message is a JSON-RPC-style notification with method and params.
type Message struct {
	Method string          `json:"method"`
	Params json.RawMessage `json:"params"`
}

// ReadyParams is sent by the Python runtime on startup.
type ReadyParams struct {
	Version string `json:"version"`
	PID     int    `json:"pid"`
}

// ExecuteParams is sent to the runtime to execute a cell.
type ExecuteParams struct {
	ID   string `json:"id"`
	Code string `json:"code"`
}

// StreamParams is sent by the runtime for stdout/stderr output.
type StreamParams struct {
	ID   string `json:"id"`
	Name string `json:"name"` // "stdout" or "stderr"
	Text string `json:"text"`
}

// ExecuteResultParams is sent by the runtime for expression results.
type ExecuteResultParams struct {
	ID   string            `json:"id"`
	Data map[string]string `json:"data"`
}

// ErrorParams is sent by the runtime for execution errors.
type ErrorParams struct {
	ID        string   `json:"id"`
	Ename     string   `json:"ename"`
	Evalue    string   `json:"evalue"`
	Traceback []string `json:"traceback"`
}

// StatusParams is sent by the runtime for busy/idle transitions.
type StatusParams struct {
	ID    string `json:"id"`
	State string `json:"state"` // "busy" or "idle"
}
