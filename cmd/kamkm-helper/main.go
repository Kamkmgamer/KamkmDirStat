//go:build linux

// kamkm-helper scans a folder on a Linux server for KamkmDirStat. It speaks the same
// protocol as remote_report.py: a "SSE2 gzip" line, then gzip-compressed JSON frames with
// progress and the finished overview, then one folder view for each request read from
// standard input, or search results for a search request. It walks folders on every core, which is several times faster than find
// and Python. The app stores it in ~/.cache/kamkmdirstat on the server.
//
// Usage: kamkm-helper report ROOT ONE_FILE_SYSTEM(0 or 1)
package main

import (
	"bufio"
	"bytes"
	"cmp"
	"context"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"os"
	"path"
	"runtime"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unicode/utf8"
	"unsafe"

	"github.com/Kamkmgamer/KamkmDirStat/internal/dirview"
	"github.com/Kamkmgamer/KamkmDirStat/internal/search"
	"github.com/Kamkmgamer/KamkmDirStat/internal/wire"
	"golang.org/x/sys/unix"
)

// fileEntry is a pointer-free value representing one non-directory entry inside its
// parent dirNode. Its UTF-8 name lives in dirNode.nameSlab[nameOff : nameOff+nameLen].
type fileEntry struct {
	size    int64
	nameOff uint32
	nameLen uint16
}

type dirNode struct {
	name       string
	parent     *dirNode
	subdirs    []*dirNode
	files      []fileEntry
	nameSlab   []byte
	size       int64
	ownSize    int64
	fileCount  int
	id         int
	incomplete bool
}

const (
	direntInoOff    = int(unsafe.Offsetof(unix.Dirent{}.Ino))
	direntReclenOff = int(unsafe.Offsetof(unix.Dirent{}.Reclen))
	direntTypeOff   = int(unsafe.Offsetof(unix.Dirent{}.Type))
	direntNameOff   = int(unsafe.Offsetof(unix.Dirent{}.Name))
)

type progress struct {
	Mode        string `json:"mode"`
	Files       int64  `json:"files"`
	Directories int64  `json:"directories"`
	Entries     int64  `json:"entries"`
	Bytes       int64  `json:"bytes"`
	Expected    int64  `json:"expected,omitempty"`
}

var out = bufio.NewWriterSize(os.Stdout, 64<<10)

func send(v any) {
	err := wire.Write(out, v)
	if out.Flush() != nil {
		os.Exit(0) // the app went away
	}
	if err != nil {
		panic(err)
	}
}

func main() {
	if len(os.Args) != 4 || os.Args[1] != "report" {
		fmt.Fprintln(os.Stderr, "usage: kamkm-helper report ROOT 0|1")
		os.Exit(2)
	}
	root, oneFS := os.Args[2], os.Args[3] == "1"
	fmt.Fprintln(out, "SSE2 gzip")
	out.Flush()
	var st unix.Stat_t
	if unix.Stat(root, &st) != nil || st.Mode&unix.S_IFMT != unix.S_IFDIR {
		send(map[string]string{"type": "error", "error": "The remote path must be a directory."})
		return
	}
	w := &walker{oneFS: oneFS, device: st.Dev, links: map[[2]uint64][]linkedName{}}
	rootOwn := st.Blocks * 512
	w.root = &dirNode{name: root, size: rootOwn, ownSize: rootOwn}
	w.dirs = []*dirNode{w.root}
	w.entries.Add(1)
	w.bytes.Add(w.root.size)
	w.nameBytes.Add(int64(len(root)))
	if oneFS && isMountPoint(root, st.Dev) {
		var fs unix.Statfs_t
		if unix.Statfs(root, &fs) == nil && fs.Files > fs.Ffree {
			w.expected = int64(fs.Files - fs.Ffree)
		}
	}
	send(map[string]any{"type": "progress", "progress": w.progress()})
	done, stopped := make(chan struct{}), make(chan struct{})
	go func() {
		defer close(stopped)
		ticker := time.NewTicker(750 * time.Millisecond)
		defer ticker.Stop()
		for {
			select {
			case <-done:
				return
			case <-ticker.C:
				send(map[string]any{"type": "progress", "progress": w.progress()})
			}
		}
	}()
	w.walk(root)
	close(done)
	<-stopped // no progress may follow the finished report
	w.finish()
	send(map[string]any{"type": "done", "view": w.view(0), "progress": w.progress(), "errors": w.errors, "errorCount": w.errorCount, "features": []string{"search"}})

	in := bufio.NewScanner(os.Stdin)
	in.Buffer(make([]byte, 4096), 4096)
	var index *search.Index
	for in.Scan() {
		var request struct {
			Type  string       `json:"type"`
			ID    *int         `json:"id"`
			Query search.Query `json:"query"`
		}
		if json.Unmarshal(in.Bytes(), &request) != nil || request.Type == "close" {
			return
		}
		if request.Type == "search" {
			if index == nil {
				index = w.index()
			}
			result, err := index.Search(context.Background(), request.Query)
			if err != nil {
				send(map[string]string{"type": "error", "error": err.Error()})
				continue
			}
			send(map[string]any{"type": "search", "search": result})
			continue
		}
		if request.Type != "view" {
			send(map[string]string{"type": "error", "error": "The server scanner does not understand the request " + request.Type + "."})
			continue
		}
		if request.ID == nil || *request.ID < 0 || *request.ID >= len(w.dirs) {
			send(map[string]string{"type": "error", "error": "That folder is not in the scan results."})
			continue
		}
		send(map[string]any{"type": "view", "view": w.view(*request.ID)})
	}
}

func isMountPoint(p string, device uint64) bool {
	if p == "/" {
		return true
	}
	var parent unix.Stat_t
	return unix.Lstat(path.Dir(path.Clean(p)), &parent) == nil && parent.Dev != device
}

type walker struct {
	root     *dirNode
	oneFS    bool
	device   uint64
	expected int64

	mu    sync.Mutex
	dirs  []*dirNode
	links map[[2]uint64][]linkedName // files with several names, counted once in finish

	errMu      sync.Mutex
	errors     []string
	errorCount int

	files, directories, entries, bytes, nameBytes atomic.Int64
}

func (w *walker) progress() progress {
	return progress{Mode: "remote", Files: w.files.Load(), Directories: w.directories.Load(), Entries: w.entries.Load(),
		Bytes: w.bytes.Load(), Expected: w.expected}
}

func (w *walker) fail(n *dirNode, p string, err error) {
	message := err.Error()
	if errno, ok := err.(unix.Errno); ok {
		message = errno.Error()
	}
	if message != "" {
		message = strings.ToUpper(message[:1]) + message[1:]
	}
	w.errMu.Lock()
	w.errorCount++
	if len(w.errors) < 200 {
		w.errors = append(w.errors, fmt.Sprintf("find: '%s': %s", p, message))
	}
	w.errMu.Unlock()
	w.mu.Lock()
	for ; n != nil && !n.incomplete; n = n.parent {
		n.incomplete = true
	}
	w.mu.Unlock()
}

// linkedName is one name of a file with several hard links.
type linkedName struct {
	dir  *dirNode
	idx  int32
	path string
}

type job struct {
	n    *dirNode
	p    string
	root bool // the scan root may be a symbolic link, as with find -H
}

// walk lists folders with one worker per core, taking the newest folder first.
func (w *walker) walk(root string) {
	workers := min(32, max(4, runtime.NumCPU()))
	var mu sync.Mutex
	cond := sync.NewCond(&mu)
	stack := []job{{w.root, root, true}}
	active := 0
	var wg sync.WaitGroup
	for range workers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			scratch := make([]byte, 64<<10)
			for {
				mu.Lock()
				for len(stack) == 0 && active > 0 {
					cond.Wait()
				}
				if len(stack) == 0 {
					mu.Unlock()
					cond.Broadcast()
					return
				}
				j := stack[len(stack)-1]
				stack = stack[:len(stack)-1]
				active++
				mu.Unlock()
				subs := w.visit(j, scratch)
				mu.Lock()
				stack = append(stack, subs...)
				active--
				nSubs := len(subs)
				doneAll := len(stack) == 0 && active == 0
				mu.Unlock()
				if doneAll || nSubs > 1 {
					cond.Broadcast()
				} else if nSubs == 1 {
					cond.Signal()
				}
			}
		}()
	}
	wg.Wait()
}

// visit lists one folder via unix.Getdents and returns its subfolders to visit.
func (w *walker) visit(j job, scratch []byte) []job {
	n, p := j.n, j.p
	flags := unix.O_RDONLY | unix.O_DIRECTORY | unix.O_CLOEXEC
	if !j.root {
		flags |= unix.O_NOFOLLOW
	}
	fd, err := unix.Open(p, flags, 0)
	if err != nil {
		w.fail(n, p, err)
		return nil
	}
	var subs []job
	var newDirs []*dirNode
	var linked []linkedName
	var linkKeys [][2]uint64
	var localEntries, localFiles, localFileBytes, localDirBytes, localNameBytes int64
	for {
		nread, err := unix.Getdents(fd, scratch)
		if err != nil {
			if err == unix.EINTR {
				continue
			}
			w.fail(n, p, err)
			break
		}
		if nread <= 0 {
			break
		}
		for off := 0; off < nread; {
			if off+direntNameOff > nread {
				break
			}
			reclen := int(binary.NativeEndian.Uint16(scratch[off+direntReclenOff : off+direntReclenOff+2]))
			if reclen <= direntNameOff || off+reclen > nread {
				break
			}
			ino := binary.NativeEndian.Uint64(scratch[off+direntInoOff : off+direntInoOff+8])
			dtype := scratch[off+direntTypeOff]
			nameBytes := scratch[off+direntNameOff : off+reclen]
			off += reclen
			if ino == 0 {
				continue
			}
			if nul := bytes.IndexByte(nameBytes, 0); nul >= 0 {
				nameBytes = nameBytes[:nul]
			}
			if len(nameBytes) == 0 || (nameBytes[0] == '.' && (len(nameBytes) == 1 || (len(nameBytes) == 2 && nameBytes[1] == '.'))) {
				continue
			}
			if dtype == unix.DT_LNK {
				localEntries++
				continue // links are not followed or counted; 0 Fstatat syscalls and 0 allocs
			}
			rawName := string(nameBytes)
			var st unix.Stat_t
			if err := unix.Fstatat(fd, rawName, &st, unix.AT_SYMLINK_NOFOLLOW); err != nil {
				// A folder that may be listed but not entered: its entries cannot be measured,
				// which find reports for each one.
				if err != unix.ENOENT {
					w.fail(n, joinPath(p, rawName), err)
				}
				continue
			}
			localEntries++
			kind := st.Mode & unix.S_IFMT
			if kind == unix.S_IFLNK {
				continue // fallback for filesystems returning DT_UNKNOWN
			}
			entrySize := st.Blocks * 512
			if kind == unix.S_IFDIR {
				clean := cleanName(rawName)
				child := &dirNode{name: clean, parent: n, size: entrySize, ownSize: entrySize}
				n.subdirs = append(n.subdirs, child)
				newDirs = append(newDirs, child)
				if !w.oneFS || st.Dev == w.device {
					subs = append(subs, job{n: child, p: joinPath(p, rawName)})
				}
				localDirBytes += entrySize
				localNameBytes += int64(len(clean))
				continue
			}
			nameOff := uint32(len(n.nameSlab))
			n.nameSlab = appendCleanBytes(n.nameSlab, nameBytes)
			nameLen := len(n.nameSlab) - int(nameOff)
			if nameLen > 0xFFFF {
				nameLen = 0xFFFF
				n.nameSlab = n.nameSlab[:int(nameOff)+nameLen]
			}
			localNameBytes += int64(nameLen)
			idx := int32(len(n.files))
			n.files = append(n.files, fileEntry{size: entrySize, nameOff: nameOff, nameLen: uint16(nameLen)})
			if kind == unix.S_IFREG && st.Nlink > 1 {
				linked = append(linked, linkedName{dir: n, idx: idx, path: joinPath(p, rawName)})
				linkKeys = append(linkKeys, [2]uint64{st.Dev, st.Ino})
				continue
			}
			localFiles++
			localFileBytes += entrySize
		}
	}
	unix.Close(fd)
	if len(newDirs) > 0 || len(linked) > 0 {
		w.mu.Lock()
		for _, d := range newDirs {
			d.id = len(w.dirs)
			w.dirs = append(w.dirs, d)
		}
		for i, l := range linked {
			w.links[linkKeys[i]] = append(w.links[linkKeys[i]], l)
		}
		w.mu.Unlock()
	}
	localFiles += int64(len(linked)) // hardlink sizes are added in finish
	n.fileCount += int(localFiles)
	n.size += localFileBytes
	w.entries.Add(localEntries)
	w.files.Add(localFiles)
	w.directories.Add(int64(len(newDirs)))
	w.bytes.Add(localDirBytes + localFileBytes)
	w.nameBytes.Add(localNameBytes)
	return subs
}

func joinPath(dir, name string) string {
	if strings.HasSuffix(dir, "/") {
		return dir + name
	}
	return dir + "/" + name
}

// cleanName replaces each byte that is not valid UTF-8, as the Python report does.
func cleanName(s string) string {
	if utf8.ValidString(s) {
		return s
	}
	var b strings.Builder
	for i := 0; i < len(s); {
		r, size := utf8.DecodeRuneInString(s[i:])
		if r == utf8.RuneError && size == 1 {
			b.WriteRune(utf8.RuneError)
		} else {
			b.WriteString(s[i : i+size])
		}
		i += size
	}
	return b.String()
}

// appendCleanBytes appends src to dst, replacing each invalid UTF-8 byte with U+FFFD.
func appendCleanBytes(dst, src []byte) []byte {
	if utf8.Valid(src) {
		return append(dst, src...)
	}
	for i := 0; i < len(src); {
		r, size := utf8.DecodeRune(src[i:])
		if r == utf8.RuneError && size == 1 {
			dst = utf8.AppendRune(dst, utf8.RuneError)
		} else {
			dst = append(dst, src[i:i+size]...)
		}
		i += size
	}
	return dst
}

// finish resolves hardlinks, sorts every folder's subdirs and files separately by size,
// and adds each folder's totals to its parent. Folders are numbered after their parents,
// so a reverse pass sums each subtree once.
func (w *walker) finish() {
	if w.errorCount > 0 {
		w.root.incomplete = true
	}
	// A file with several names is counted once, at its alphabetically first path, so the
	// result does not depend on the order the folders were read in. Zero duplicates BEFORE
	// sorting d.files so recorded indices stay valid.
	for _, names := range w.links {
		first := 0
		for i := range names {
			if names[i].path < names[first].path {
				first = i
			}
		}
		for i, l := range names {
			fe := &l.dir.files[l.idx]
			if i != first {
				fe.size = 0
				continue
			}
			l.dir.size += fe.size
			w.bytes.Add(fe.size)
		}
	}
	w.links = nil
	for i := len(w.dirs) - 1; i >= 0; i-- {
		d := w.dirs[i]
		slices.SortFunc(d.subdirs, func(a, b *dirNode) int {
			if c := cmp.Compare(b.size, a.size); c != 0 {
				return c
			}
			return strings.Compare(a.name, b.name)
		})
		slab := d.nameSlab
		slices.SortFunc(d.files, func(a, b fileEntry) int {
			if c := cmp.Compare(b.size, a.size); c != 0 {
				return c
			}
			return bytes.Compare(
				slab[a.nameOff:a.nameOff+uint32(a.nameLen)],
				slab[b.nameOff:b.nameOff+uint32(b.nameLen)],
			)
		})
		if d.parent != nil {
			d.parent.size += d.size
			d.parent.fileCount += d.fileCount
		}
	}
}

// index makes the search index the first time the user searches this scan.
func (w *walker) index() *search.Index {
	b := search.NewBuilder(int(w.entries.Load()), int(w.nameBytes.Load()))
	b.Add(w.root.name, -1, w.root.size, true, 0)
	for _, d := range w.dirs {
		for _, c := range d.subdirs {
			b.Add(c.name, d.id, c.size, true, c.id)
		}
		slab := d.nameSlab
		for i := range d.files {
			fe := d.files[i]
			b.AddBytes(slab[fe.nameOff:fe.nameOff+uint32(fe.nameLen)], d.id, fe.size, false, 0)
		}
	}
	return b.Finish()
}

// view is one folder's report: its largest 500 entries and a treemap of what is beneath
// it, built with the same code and limits as the app's own scans.
func (w *walker) view(id int) dirview.View {
	n := w.dirs[id]
	var trail []dirview.Crumb
	for p := n; p != nil; p = p.parent {
		trail = append(trail, dirview.Crumb{ID: p.id, Name: p.name})
	}
	slices.Reverse(trail)
	v, _ := dirview.Build[viewEntry](dirSource{}, trail, viewEntry{dir: n, fileIdx: -1}, mergeChildren(n))
	return v
}

type viewEntry struct {
	dir     *dirNode
	fileIdx int32 // -1 for a directory, >= 0 for dir.files[fileIdx]
}

// dirSource reads the finished scan, whose subdirs and files are already sorted by size.
type dirSource struct{}

func (dirSource) Item(e viewEntry) dirview.Item {
	if e.fileIdx < 0 {
		d := e.dir
		return dirview.Item{
			Name:       d.name,
			Size:       d.size,
			OwnSize:    d.ownSize,
			Files:      d.fileCount,
			Directory:  true,
			ID:         d.id,
			Incomplete: d.incomplete,
		}
	}
	fe := e.dir.files[e.fileIdx]
	return dirview.Item{
		Name:  string(e.dir.nameSlab[fe.nameOff : fe.nameOff+uint32(fe.nameLen)]),
		Size:  fe.size,
		Files: 1,
	}
}

func (dirSource) Children(e viewEntry) ([]viewEntry, error) {
	if e.fileIdx >= 0 {
		return nil, nil
	}
	return mergeChildren(e.dir), nil
}

func mergeChildren(d *dirNode) []viewEntry {
	ns, nf := len(d.subdirs), len(d.files)
	out := make([]viewEntry, 0, ns+nf)
	slab := d.nameSlab
	si, fi := 0, 0
	for si < ns && fi < nf {
		sd := d.subdirs[si]
		fe := d.files[fi]
		var takeDir bool
		if sd.size != fe.size {
			takeDir = sd.size > fe.size
		} else {
			takeDir = compareStringBytes(sd.name, slab[fe.nameOff:fe.nameOff+uint32(fe.nameLen)]) <= 0
		}
		if takeDir {
			out = append(out, viewEntry{dir: sd, fileIdx: -1})
			si++
		} else {
			out = append(out, viewEntry{dir: d, fileIdx: int32(fi)})
			fi++
		}
	}
	for ; si < ns; si++ {
		out = append(out, viewEntry{dir: d.subdirs[si], fileIdx: -1})
	}
	for ; fi < nf; fi++ {
		out = append(out, viewEntry{dir: d, fileIdx: int32(fi)})
	}
	return out
}

func compareStringBytes(a string, b []byte) int {
	n := min(len(a), len(b))
	for i := range n {
		if a[i] != b[i] {
			if a[i] < b[i] {
				return -1
			}
			return 1
		}
	}
	return cmp.Compare(len(a), len(b))
}
