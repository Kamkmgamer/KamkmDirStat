package main

import (
	"context"
	"encoding/binary"
	"io/fs"
	"path/filepath"
	"runtime"
	"sync"
	"sync/atomic"
	"time"
	"unicode/utf16"
	"unsafe"

	"github.com/Kamkmgamer/KamkmDirStat/internal/fslist"
	"golang.org/x/sys/windows"
)

// Removing a folder tree on Windows. os.RemoveAll lists each folder, then opens every file
// by its full path and deletes it, one at a time, and every delete waits for the file
// system. Here many workers remove the tree at once. Each file is opened relative to its
// folder's handle, so no path is parsed again and long paths need nothing special, and is
// deleted with POSIX semantics, which takes its name away at once and ignores the read-only
// attribute. Links are removed, never followed: every open is of the link itself.

const (
	rmChunk                    = 128 // files deleted by one task
	rmListBuf                  = 64 << 10
	nameSurrogateTag           = 0x20000000 // the reparse tags of links: junctions, symbolic links and the like
	fileDispositionInformation = 13
)

type rmDir struct {
	h       windows.Handle
	path    string
	parent  *rmDir
	pending atomic.Int32 // listing and child tasks still running
	keep    bool         // the folder whose contents are removed, which stays
}

type rmEntry struct {
	name string
	size int64
}

type rmTask struct {
	parent *rmDir
	sub    string    // a folder to list and remove
	files  []rmEntry // or files and links to delete
}

type remover struct {
	ctx   context.Context
	freed *atomic.Int64

	mu          sync.Mutex
	cond        sync.Cond
	stack       []rmTask
	outstanding int

	posix  atomic.Bool // whether the file system takes POSIX-style deletes
	failed atomic.Int64
	errMu  sync.Mutex
	err    error
}

// Listing buffers live on the heap. Placed on a goroutine's stack, a buffer this large made
// the listing fail with "Invalid access to memory location".
var rmBufs = sync.Pool{New: func() any { return new([rmListBuf]byte) }}

// Deleting stops getting faster at about 8 workers, as the file system and the virus
// scanner take their locks.
func rmWorkers() int { return min(16, max(4, runtime.NumCPU())) }

// removeAllFast removes p and everything below it, or with keepRoot only what is inside p,
// without following links. freed, when not nil, grows by each file's size as it goes. It
// returns how many entries could not be removed and the first error.
func removeAllFast(ctx context.Context, p string, keepRoot bool, freed *atomic.Int64) (int, error) {
	if ctx.Err() != nil {
		return 0, ctx.Err()
	}
	// The \\?\ form is passed on as it is, so the path is made full and plain first: one with
	// / or .. would not be found, and would look already gone.
	p, err := filepath.Abs(p)
	if err != nil {
		return 1, &fs.PathError{Op: "remove", Path: p, Err: err}
	}
	name, err := windows.UTF16PtrFromString(fslist.LongPath(p))
	if err != nil {
		return 1, &fs.PathError{Op: "remove", Path: p, Err: err}
	}
	open := func(access uint32) (windows.Handle, error) {
		return windows.CreateFile(name, access, windows.FILE_SHARE_READ|windows.FILE_SHARE_WRITE|windows.FILE_SHARE_DELETE,
			nil, windows.OPEN_EXISTING, windows.FILE_FLAG_BACKUP_SEMANTICS|windows.FILE_FLAG_OPEN_REPARSE_POINT, 0)
	}
	access := uint32(windows.FILE_LIST_DIRECTORY | windows.FILE_READ_ATTRIBUTES | windows.SYNCHRONIZE)
	if !keepRoot {
		access |= windows.DELETE
	}
	h, err := open(access)
	if err != nil && !keepRoot {
		// A file that is open without sharing reads can still be deleted.
		h, err = open(windows.DELETE | windows.FILE_READ_ATTRIBUTES | windows.SYNCHRONIZE)
	}
	if err != nil {
		if err == windows.ERROR_FILE_NOT_FOUND || err == windows.ERROR_PATH_NOT_FOUND {
			return 0, nil
		}
		return 1, &fs.PathError{Op: "remove", Path: p, Err: err}
	}
	var tag struct{ attrs, tag uint32 }
	if err := windows.GetFileInformationByHandleEx(h, windows.FileAttributeTagInfo, (*byte)(unsafe.Pointer(&tag)), uint32(unsafe.Sizeof(tag))); err != nil {
		windows.CloseHandle(h)
		return 1, &fs.PathError{Op: "remove", Path: p, Err: err}
	}
	r := &remover{ctx: ctx, freed: freed}
	r.cond.L = &r.mu
	r.posix.Store(true)
	isDir := tag.attrs&windows.FILE_ATTRIBUTE_DIRECTORY != 0
	isLink := tag.attrs&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 && tag.tag&nameSurrogateTag != 0
	if !isDir || isLink {
		defer windows.CloseHandle(h)
		if keepRoot {
			return 1, &fs.PathError{Op: "remove", Path: p, Err: windows.ERROR_DIRECTORY}
		}
		if err := r.dispose(h, p); err != nil {
			return 1, err
		}
		return 0, nil
	}

	root := &rmDir{h: h, path: p, keep: keepRoot}
	root.pending.Store(1)
	r.outstanding = 1
	r.stack = append(r.stack, rmTask{parent: nil, sub: ""})
	var wg sync.WaitGroup
	for range rmWorkers() {
		wg.Go(func() { r.work(root) })
	}
	wg.Wait()
	if r.err == nil && ctx.Err() != nil {
		return int(r.failed.Load()), ctx.Err()
	}
	return int(r.failed.Load()), r.err
}

func (r *remover) work(root *rmDir) {
	for {
		r.mu.Lock()
		for len(r.stack) == 0 && r.outstanding > 0 {
			r.cond.Wait()
		}
		if r.outstanding == 0 {
			r.mu.Unlock()
			return
		}
		t := r.stack[len(r.stack)-1]
		r.stack = r.stack[:len(r.stack)-1]
		r.mu.Unlock()

		switch {
		case t.parent == nil:
			r.list(root)
		case t.files != nil:
			r.deleteFiles(t.parent, t.files)
			r.done(t.parent)
		default:
			r.openSub(t.parent, t.sub)
		}

		r.mu.Lock()
		r.outstanding--
		if r.outstanding == 0 {
			r.cond.Broadcast()
		}
		r.mu.Unlock()
	}
}

func (r *remover) push(ts []rmTask) {
	if len(ts) == 0 {
		return
	}
	r.mu.Lock()
	r.stack = append(r.stack, ts...)
	r.outstanding += len(ts)
	r.mu.Unlock()
	if len(ts) == 1 {
		r.cond.Signal()
	} else {
		r.cond.Broadcast()
	}
}

func (r *remover) fail(path string, err error) {
	r.failed.Add(1)
	if st, ok := err.(windows.NTStatus); ok {
		err = st.Errno()
	}
	r.errMu.Lock()
	if r.err == nil {
		r.err = &fs.PathError{Op: "remove", Path: path, Err: err}
	}
	r.errMu.Unlock()
}

// openSub opens a folder found in parent and lists it.
func (r *remover) openSub(parent *rmDir, name string) {
	path := filepath.Join(parent.path, name)
	if r.ctx.Err() != nil {
		r.done(parent)
		return
	}
	access := uint32(windows.DELETE | windows.FILE_LIST_DIRECTORY | windows.FILE_READ_ATTRIBUTES | windows.SYNCHRONIZE)
	if !r.posix.Load() {
		access |= windows.FILE_WRITE_ATTRIBUTES
	}
	h, err := ntOpen(parent.h, name, access, windows.FILE_DIRECTORY_FILE)
	if err != nil {
		if err != windows.STATUS_OBJECT_NAME_NOT_FOUND {
			r.fail(path, err)
		}
		r.done(parent)
		return
	}
	d := &rmDir{h: h, path: path, parent: parent}
	d.pending.Store(1)
	r.list(d)
}

// list reads a whole folder, then hands its files and folders out as tasks.
func (r *remover) list(d *rmDir) {
	bp := rmBufs.Get().(*[rmListBuf]byte)
	defer rmBufs.Put(bp)
	buf := bp[:]
	var files []rmEntry
	var tasks []rmTask
	for r.ctx.Err() == nil {
		err := windows.GetFileInformationByHandleEx(d.h, windows.FileFullDirectoryInfo, &buf[0], uint32(len(buf)))
		if err == windows.ERROR_NO_MORE_FILES {
			break
		}
		if err != nil {
			r.fail(d.path, err)
			break
		}
		for off := 0; ; {
			// FILE_FULL_DIR_INFO
			e := buf[off:]
			next := binary.LittleEndian.Uint32(e[0:])
			size := int64(binary.LittleEndian.Uint64(e[40:]))
			attrs := binary.LittleEndian.Uint32(e[56:])
			nameLen := binary.LittleEndian.Uint32(e[60:]) / 2
			reparseTag := binary.LittleEndian.Uint32(e[64:])
			name := string(utf16.Decode(unsafe.Slice((*uint16)(unsafe.Pointer(&e[68])), nameLen)))
			if name != "." && name != ".." {
				isLink := attrs&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 && reparseTag&nameSurrogateTag != 0
				switch {
				case attrs&windows.FILE_ATTRIBUTE_DIRECTORY != 0 && !isLink:
					tasks = append(tasks, rmTask{parent: d, sub: name})
				case attrs&windows.FILE_ATTRIBUTE_DIRECTORY != 0:
					files = append(files, rmEntry{name: name})
				default:
					files = append(files, rmEntry{name: name, size: size})
				}
				if len(files) == rmChunk {
					tasks = append(tasks, rmTask{parent: d, files: files})
					files = nil
				}
			}
			if next == 0 {
				break
			}
			off += int(next)
		}
	}
	if len(files) > 0 {
		tasks = append(tasks, rmTask{parent: d, files: files})
	}
	d.pending.Add(int32(len(tasks)))
	r.push(tasks)
	r.done(d)
}

func (r *remover) deleteFiles(d *rmDir, files []rmEntry) {
	for _, f := range files {
		if r.ctx.Err() != nil {
			return
		}
		access := uint32(windows.DELETE | windows.SYNCHRONIZE)
		if !r.posix.Load() {
			access |= windows.FILE_READ_ATTRIBUTES | windows.FILE_WRITE_ATTRIBUTES
		}
		h, err := ntOpen(d.h, f.name, access, 0)
		if err == nil {
			err = r.disposeQuiet(h)
			windows.CloseHandle(h)
		}
		switch {
		case err == nil || err == windows.STATUS_OBJECT_NAME_NOT_FOUND:
			if r.freed != nil && f.size > 0 {
				r.freed.Add(f.size)
			}
		default:
			r.fail(filepath.Join(d.path, f.name), err)
		}
	}
}

// done counts off one of d's tasks; after the last, d is removed and its parent told.
func (r *remover) done(d *rmDir) {
	for d != nil && d.pending.Add(-1) == 0 {
		if !d.keep && r.ctx.Err() == nil {
			// A folder left holding what could not be removed was counted through that.
			if err := r.disposeQuiet(d.h); err != nil && (err != windows.STATUS_DIRECTORY_NOT_EMPTY || r.failed.Load() == 0) {
				r.fail(d.path, err)
			}
		}
		windows.CloseHandle(d.h)
		d = d.parent
	}
}

func (r *remover) dispose(h windows.Handle, path string) error {
	if err := r.disposeQuiet(h); err != nil {
		if st, ok := err.(windows.NTStatus); ok {
			err = st.Errno()
		}
		return &fs.PathError{Op: "remove", Path: path, Err: err}
	}
	return nil
}

// disposeQuiet deletes what h is open on.
func (r *remover) disposeQuiet(h windows.Handle) error {
	var iosb windows.IO_STATUS_BLOCK
	if r.posix.Load() {
		flags := uint32(windows.FILE_DISPOSITION_DELETE | windows.FILE_DISPOSITION_POSIX_SEMANTICS | windows.FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE)
		err := windows.NtSetInformationFile(h, &iosb, (*byte)(unsafe.Pointer(&flags)), 4, windows.FileDispositionInformationEx)
		switch err {
		case windows.STATUS_INVALID_PARAMETER, windows.STATUS_NOT_SUPPORTED, windows.STATUS_INVALID_INFO_CLASS, windows.STATUS_INVALID_DEVICE_REQUEST:
			// Older Windows, or a file system such as FAT. Later opens also ask for the
			// access that clearing the read-only attribute needs.
			r.posix.Store(false)
		default:
			return err
		}
	}
	del := byte(1)
	err := windows.NtSetInformationFile(h, &iosb, &del, 1, fileDispositionInformation)
	if err == windows.STATUS_CANNOT_DELETE {
		// Read-only: clear the attribute and try again.
		var basic struct {
			times [4]int64
			attrs uint32
			_     uint32
		}
		if windows.GetFileInformationByHandleEx(h, windows.FileBasicInfo, (*byte)(unsafe.Pointer(&basic)), uint32(unsafe.Sizeof(basic))) == nil &&
			basic.attrs&windows.FILE_ATTRIBUTE_READONLY != 0 {
			basic.times = [4]int64{}
			basic.attrs &^= windows.FILE_ATTRIBUTE_READONLY
			if basic.attrs == 0 {
				basic.attrs = windows.FILE_ATTRIBUTE_NORMAL
			}
			if windows.SetFileInformationByHandle(h, windows.FileBasicInfo, (*byte)(unsafe.Pointer(&basic)), uint32(unsafe.Sizeof(basic))) == nil {
				err = windows.NtSetInformationFile(h, &iosb, &del, 1, fileDispositionInformation)
			}
		}
	}
	// Without POSIX semantics a folder keeps the names of deleted files until every handle
	// to them closes, which a virus scanner may hold a moment longer.
	for try := 0; err == windows.STATUS_DIRECTORY_NOT_EMPTY && try < 20; try++ {
		time.Sleep(5 * time.Millisecond)
		err = windows.NtSetInformationFile(h, &iosb, &del, 1, fileDispositionInformation)
	}
	return err
}

// ntOpen opens name inside the folder that parent is open on, never following a link.
func ntOpen(parent windows.Handle, name string, access, options uint32) (windows.Handle, error) {
	us, err := windows.NewNTUnicodeString(name)
	if err != nil {
		return windows.InvalidHandle, err
	}
	oa := windows.OBJECT_ATTRIBUTES{RootDirectory: parent, ObjectName: us}
	oa.Length = uint32(unsafe.Sizeof(oa))
	var iosb windows.IO_STATUS_BLOCK
	var h windows.Handle
	err = windows.NtCreateFile(&h, access|windows.SYNCHRONIZE, &oa, &iosb, nil, 0,
		windows.FILE_SHARE_READ|windows.FILE_SHARE_WRITE|windows.FILE_SHARE_DELETE, windows.FILE_OPEN,
		options|windows.FILE_OPEN_REPARSE_POINT|windows.FILE_SYNCHRONOUS_IO_NONALERT|windows.FILE_OPEN_FOR_BACKUP_INTENT, 0, 0)
	if err != nil {
		return windows.InvalidHandle, err
	}
	return h, nil
}
