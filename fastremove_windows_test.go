package main

import (
	"context"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"testing"

	"golang.org/x/sys/windows"
)

// A file open without delete sharing stays, with its folders, and the rest goes.
func TestRemoveAllFastFileInUse(t *testing.T) {
	root := filepath.Join(t.TempDir(), "tree")
	devTree(t, root, 4)
	busy := filepath.Join(root, "pkg2", "lib", "d1", "busy.log")
	writeSized(t, busy, 10)
	name, _ := windows.UTF16PtrFromString(busy)
	h, err := windows.CreateFile(name, windows.GENERIC_READ, windows.FILE_SHARE_READ, nil, windows.OPEN_EXISTING, 0, 0)
	if err != nil {
		t.Fatal(err)
	}
	failed, err := removeAllFast(context.Background(), root, false, nil)
	windows.CloseHandle(h)
	var pe *fs.PathError
	if failed != 1 || !errors.As(err, &pe) || pe.Path != busy {
		t.Fatalf("failed %d, err %v", failed, err)
	}
	if _, err := os.Lstat(busy); err != nil {
		t.Fatal("the open file is gone")
	}
	if _, err := os.Lstat(filepath.Join(root, "pkg0")); !os.IsNotExist(err) {
		t.Fatal("the rest was not removed")
	}
	if left, _ := os.ReadDir(root); len(left) != 1 {
		t.Fatalf("left %v", left)
	}
}
