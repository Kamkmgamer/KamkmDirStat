package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"io/fs"
	"log"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
)

// Deleting a folder for good takes as long as the file system needs for every file in it:
// with a virus scanner watching, a few thousand files a second at best, so a large
// node_modules takes minutes. Instead the folder is first renamed, in its own folder, to a
// name that marks it as being deleted, which is instant, and is deleted in the background.
// Windows refuses to rename a folder while a file inside it is open, so a folder that was
// moved aside holds nothing in use and its deletion is very likely to succeed. When it
// cannot be moved, it is deleted in place, which says what was in use.
//
// The folders being deleted are listed in a file beside the settings, so deleting goes on
// when the app starts again after it was closed or stopped.

const detachPrefix = ".kamkm-deleting-"

// detachFolders is whether folders are moved aside to be deleted. Tests turn it off.
var detachFolders = true

var detached struct {
	sync.Mutex
	queue   []string
	running bool
	idle    *sync.Cond // tests wait for the queue to empty
}

// removeDetached moves the folder p aside and deletes it in the background. It reports
// false, leaving p in place, when p is not a folder or cannot be moved.
func removeDetached(p string) bool {
	if !detachFolders {
		return false
	}
	info, err := os.Lstat(p)
	if err != nil || !info.IsDir() || isLink(p, info) {
		return false
	}
	var b [4]byte
	rand.Read(b[:])
	base := filepath.Base(p)
	if r := []rune(base); len(r) > 60 {
		base = string(r[:60])
	}
	dst := filepath.Join(filepath.Dir(p), detachPrefix+base+"-"+hex.EncodeToString(b[:]))
	// Listed first, so a folder moved aside is never forgotten.
	if editDetachedList(dst, true) != nil {
		return false
	}
	if os.Rename(p, dst) != nil {
		editDetachedList(dst, false)
		return false
	}
	queueDetached(dst)
	return true
}

func queueDetached(p string) {
	d := &detached
	d.Lock()
	defer d.Unlock()
	d.queue = append(d.queue, p)
	if !d.running {
		d.running = true
		go drainDetached()
	}
}

func drainDetached() {
	d := &detached
	for {
		d.Lock()
		if len(d.queue) == 0 {
			d.running = false
			if d.idle != nil {
				d.idle.Broadcast()
			}
			d.Unlock()
			return
		}
		p := d.queue[0]
		d.queue = d.queue[1:]
		d.Unlock()
		if _, err := removeAllFast(context.Background(), p, false, nil); err != nil {
			// It stays listed and is tried again when the app next starts.
			log.Printf("Deleting %s in the background: %v", p, err)
			continue
		}
		editDetachedList(p, false)
	}
}

// waitDetached waits until the background deletions finish.
func waitDetached() {
	d := &detached
	d.Lock()
	defer d.Unlock()
	if d.idle == nil {
		d.idle = sync.NewCond(&d.Mutex)
	}
	for d.running {
		d.idle.Wait()
	}
}

// resumeDetached deletes what was moved aside but not deleted when the app last ran.
func resumeDetached() {
	for _, p := range readDetachedList() {
		if _, err := os.Lstat(p); err != nil {
			editDetachedList(p, false)
			continue
		}
		queueDetached(p)
	}
}

var detachedListMu sync.Mutex

func detachedListPath() (string, error) {
	dir, err := settingsDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, "deleting.txt"), nil
}

// readDetachedList is the folders listed as being deleted. Only full paths of folders with
// the marking name are taken, so the list cannot lead to anything else.
func readDetachedList() []string {
	detachedListMu.Lock()
	defer detachedListMu.Unlock()
	return readDetachedListLocked()
}

func readDetachedListLocked() []string {
	name, err := detachedListPath()
	if err != nil {
		return nil
	}
	b, err := os.ReadFile(name)
	if err != nil {
		return nil
	}
	var out []string
	for _, line := range strings.Split(string(b), "\n") {
		line = strings.TrimSpace(line)
		if line != "" && filepath.IsAbs(line) && filepath.Clean(line) == line && strings.HasPrefix(filepath.Base(line), detachPrefix) {
			out = append(out, line)
		}
	}
	return out
}

// editDetachedList adds p to the list, or takes it out.
func editDetachedList(p string, add bool) error {
	detachedListMu.Lock()
	defer detachedListMu.Unlock()
	name, err := detachedListPath()
	if err != nil {
		return err
	}
	list := slices.DeleteFunc(readDetachedListLocked(), func(q string) bool { return q == p })
	if add {
		list = append(list, p)
	}
	if len(list) == 0 {
		if err := os.Remove(name); err != nil && !os.IsNotExist(err) {
			return err
		}
		return nil
	}
	if err := os.MkdirAll(filepath.Dir(name), 0o700); err != nil {
		return err
	}
	tmp := name + ".tmp"
	if err := os.WriteFile(tmp, []byte(strings.Join(list, "\n")+"\n"), fs.FileMode(0o600)); err != nil {
		return err
	}
	return os.Rename(tmp, name)
}
