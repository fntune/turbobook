package kernel

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"strconv"
	"strings"
)

// MessageReader reads Content-Length framed JSON messages from a stream.
type MessageReader struct {
	r *bufio.Reader
}

// NewMessageReader creates a reader over the given io.Reader.
func NewMessageReader(r io.Reader) *MessageReader {
	return &MessageReader{r: bufio.NewReader(r)}
}

// Read reads the next framed message. Returns io.EOF when the stream closes.
func (mr *MessageReader) Read() (Message, error) {
	// Read headers until blank line
	contentLen := -1
	for {
		line, err := mr.r.ReadString('\n')
		if err != nil {
			return Message{}, err
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "" {
			break
		}
		if strings.HasPrefix(line, "Content-Length: ") {
			n, err := strconv.Atoi(strings.TrimPrefix(line, "Content-Length: "))
			if err != nil {
				return Message{}, fmt.Errorf("invalid Content-Length: %w", err)
			}
			contentLen = n
		}
	}
	if contentLen < 0 {
		return Message{}, fmt.Errorf("missing Content-Length header")
	}

	// Read body
	body := make([]byte, contentLen)
	if _, err := io.ReadFull(mr.r, body); err != nil {
		return Message{}, fmt.Errorf("reading body: %w", err)
	}

	var msg Message
	if err := json.Unmarshal(body, &msg); err != nil {
		return Message{}, fmt.Errorf("parsing message: %w", err)
	}
	return msg, nil
}

// MessageWriter writes Content-Length framed JSON messages to a stream.
type MessageWriter struct {
	w io.Writer
}

// NewMessageWriter creates a writer over the given io.Writer.
func NewMessageWriter(w io.Writer) *MessageWriter {
	return &MessageWriter{w: w}
}

// Write sends a message with Content-Length framing.
func (mw *MessageWriter) Write(msg Message) error {
	body, err := json.Marshal(msg)
	if err != nil {
		return err
	}
	header := fmt.Sprintf("Content-Length: %d\r\n\r\n", len(body))
	if _, err := io.WriteString(mw.w, header); err != nil {
		return err
	}
	_, err = mw.w.Write(body)
	return err
}

// WriteNotification is a convenience for sending a method+params notification.
func (mw *MessageWriter) WriteNotification(method string, params any) error {
	raw, err := json.Marshal(params)
	if err != nil {
		return err
	}
	return mw.Write(Message{Method: method, Params: raw})
}
