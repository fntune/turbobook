package kernel

import (
	"bytes"
	"encoding/json"
	"io"
	"testing"
)

func TestMessageRoundTrip(t *testing.T) {
	var buf bytes.Buffer
	w := NewMessageWriter(&buf)
	r := NewMessageReader(&buf)

	params := map[string]string{"id": "cell-1", "name": "stdout", "text": "hello"}
	if err := w.WriteNotification("stream", params); err != nil {
		t.Fatalf("write: %v", err)
	}

	msg, err := r.Read()
	if err != nil {
		t.Fatalf("read: %v", err)
	}
	if msg.Method != "stream" {
		t.Errorf("method = %q, want %q", msg.Method, "stream")
	}

	var got StreamParams
	if err := json.Unmarshal(msg.Params, &got); err != nil {
		t.Fatalf("unmarshal params: %v", err)
	}
	if got.ID != "cell-1" || got.Name != "stdout" || got.Text != "hello" {
		t.Errorf("params = %+v", got)
	}
}

func TestMultipleMessages(t *testing.T) {
	var buf bytes.Buffer
	w := NewMessageWriter(&buf)
	r := NewMessageReader(&buf)

	for i := 0; i < 5; i++ {
		if err := w.WriteNotification("ping", map[string]int{"n": i}); err != nil {
			t.Fatalf("write %d: %v", i, err)
		}
	}

	for i := 0; i < 5; i++ {
		msg, err := r.Read()
		if err != nil {
			t.Fatalf("read %d: %v", i, err)
		}
		if msg.Method != "ping" {
			t.Errorf("msg %d method = %q", i, msg.Method)
		}
	}
}

func TestReadEOF(t *testing.T) {
	r := NewMessageReader(bytes.NewReader(nil))
	_, err := r.Read()
	if err != io.EOF {
		t.Errorf("expected io.EOF, got %v", err)
	}
}

func TestWriteNotificationMarshal(t *testing.T) {
	var buf bytes.Buffer
	w := NewMessageWriter(&buf)

	if err := w.WriteNotification("ready", ReadyParams{Version: "0.1.0", PID: 1234}); err != nil {
		t.Fatalf("write: %v", err)
	}

	r := NewMessageReader(&buf)
	msg, err := r.Read()
	if err != nil {
		t.Fatalf("read: %v", err)
	}

	var p ReadyParams
	if err := json.Unmarshal(msg.Params, &p); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if p.Version != "0.1.0" || p.PID != 1234 {
		t.Errorf("got %+v", p)
	}
}
