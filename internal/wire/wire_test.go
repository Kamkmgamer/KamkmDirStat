package wire

import (
	"bytes"
	"compress/gzip"
	"encoding/binary"
	"io"
	"testing"
)

// Verify the helper emits consecutive, independently readable frames for the Rust client.
func TestWriteFrames(t *testing.T) {
	var buf bytes.Buffer
	for _, v := range []any{map[string]string{"type": "hello"}, []int{1, 2, 3}} {
		if err := Write(&buf, v); err != nil {
			t.Fatal(err)
		}
	}
	for _, want := range []string{`{"type":"hello"}`, `[1,2,3]`} {
		var length uint32
		if err := binary.Read(&buf, binary.BigEndian, &length); err != nil {
			t.Fatal(err)
		}
		if length == 0 || int(length) > buf.Len() {
			t.Fatalf("bad frame size %d", length)
		}
		z, err := gzip.NewReader(bytes.NewReader(buf.Next(int(length))))
		if err != nil {
			t.Fatal(err)
		}
		got, err := io.ReadAll(z)
		z.Close()
		if err != nil || string(got) != want {
			t.Fatalf("want %q, got %q (%v)", want, got, err)
		}
	}
	if buf.Len() != 0 {
		t.Fatalf("%d trailing bytes", buf.Len())
	}
}
