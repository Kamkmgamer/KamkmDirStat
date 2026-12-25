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
	"sync"
)

type frameEncoder struct {
	buf bytes.Buffer
	gz  *gzip.Writer
}

var encoderPool = sync.Pool{
	New: func() any {
		e := &frameEncoder{}
		e.gz, _ = gzip.NewWriterLevel(io.Discard, 3)
		return e
	},
}

// Write sends v as one message.
func Write(dst io.Writer, v any) error {
	data, err := json.Marshal(v)
	if err != nil {
		return err
	}
	e := encoderPool.Get().(*frameEncoder)
	e.buf.Reset()
	e.buf.Write([]byte{0, 0, 0, 0})
	e.gz.Reset(&e.buf)
	_, werr := e.gz.Write(data)
	cerr := e.gz.Close()
	if werr != nil {
		if e.buf.Cap() > 4<<20 {
			e.buf = bytes.Buffer{}
		}
		encoderPool.Put(e)
		return werr
	}
	if cerr != nil {
		if e.buf.Cap() > 4<<20 {
			e.buf = bytes.Buffer{}
		}
		encoderPool.Put(e)
		return cerr
	}
	frame := e.buf.Bytes()
	binary.BigEndian.PutUint32(frame, uint32(len(frame)-4))
	_, err = dst.Write(frame)
	if e.buf.Cap() > 4<<20 {
		e.buf = bytes.Buffer{}
	}
	encoderPool.Put(e)
	return err
}
