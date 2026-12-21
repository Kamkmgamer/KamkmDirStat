// Package wire is the framing the app and the programs it runs on a server speak over an
// SSH session: a header line naming the protocol, then messages of a 4-byte big-endian
// length followed by gzip-compressed JSON. remote_report.py and remote_monitor.py write
// the same frames in Python.
package wire

import (
	"bytes"
	"compress/gzip"
	"encoding/binary"
	"encoding/json"
	"io"
)

// Write sends v as one message.
func Write(dst io.Writer, v any) error {
	data, err := json.Marshal(v)
	if err != nil {
		return err
	}
	var buf bytes.Buffer
	buf.Write(make([]byte, 4))
	z, _ := gzip.NewWriterLevel(&buf, 3)
	z.Write(data)
	z.Close()
	frame := buf.Bytes()
	binary.BigEndian.PutUint32(frame, uint32(len(frame)-4))
	_, err = dst.Write(frame)
	return err
}
