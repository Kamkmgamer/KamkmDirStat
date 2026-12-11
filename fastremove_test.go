package main

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
)

// devTree makes a folder shaped like node_modules: many packages, nested folders, small files.
func devTree(t *testing.T, root string, pkgs int) (files int, bytes int64) {
	t.Helper()
	for p := range pkgs {
		for d := range 3 {
			dir := filepath.Join(root, fmt.Sprintf("pkg%d", p), "lib", fmt.Sprintf("d%d", d))
			for f := range 5 {
				writeSized(t, filepath.Join(dir, fmt.Sprintf("f%d.js", f)), 100+f)
				files++
				bytes += int64(100 + f)
			}
		}
	}
	// A wide folder, which is split between workers.
	for f := range 600 {
		writeSized(t, filepath.Join(root, "wide", fmt.Sprintf("w%d", f)), 10)
		files++
		bytes += 10
	}
	return files, bytes
}

func TestRemoveAllFastTree(t *testing.T) {
	root := filepath.Join(t.TempDir(), "node_modules")
	_, bytes := devTree(t, root, 40)
	// Read-only files and folders, as in Go's module cache.
	ro := filepath.Join(root, "pkg0", "ro.txt")
	writeSized(t, ro, 7)
	bytes += 7
	os.Chmod(ro, 0o444)
	if runtime.GOOS != "windows" {
		os.Chmod(filepath.Join(root, "pkg1", "lib"), 0o555)
	}
	var freed atomic.Int64
	failed, err := removeAllFast(context.Background(), root, false, &freed)
	if err != nil || failed != 0 {
		t.Fatalf("failed %d: %v", failed, err)
	}
	if _, err := os.Lstat(root); !os.IsNotExist(err) {
		t.Fatalf("still there: %v", err)
	}
	if runtime.GOOS == "windows" && freed.Load() != bytes {
		t.Errorf("freed %d, want %d", freed.Load(), bytes)
	}
}

// A path written with / (or with ..) is removed, not taken as already gone.
func TestRemoveAllFastSlashedPath(t *testing.T) {
	root := filepath.Join(t.TempDir(), "a", "node_modules")
	devTree(t, root, 2)
	slashed := filepath.ToSlash(root) + "/../node_modules"
	if n, err := removeAllFast(context.Background(), slashed, false, nil); err != nil || n != 0 {
		t.Fatalf("failed %d: %v", n, err)
	}
	if _, err := os.Lstat(root); !os.IsNotExist(err) {
		t.Fatal("nothing was removed")
	}
}

func TestRemoveAllFastKeepsRootAndLinkTargets(t *testing.T) {
	dir := t.TempDir()
	other := t.TempDir()
	writeSized(t, filepath.Join(other, "keep.txt"), 5)
	devTree(t, filepath.Join(dir, "a"), 3)
	writeSized(t, filepath.Join(dir, "top.txt"), 5)
	if err := makeDirLink(other, filepath.Join(dir, "a", "linked")); err != nil {
		t.Logf("no link: %v", err)
	}
	failed, err := removeAllFast(context.Background(), dir, true, nil)
	if err != nil || failed != 0 {
		t.Fatalf("failed %d: %v", failed, err)
	}
	left, err := os.ReadDir(dir)
	if err != nil || len(left) != 0 {
		t.Fatalf("left %v, %v", left, err)
	}
	if _, err := os.Stat(filepath.Join(other, "keep.txt")); err != nil {
		t.Fatal("the link's target lost its files")
	}
}

func TestRemoveAllFastLinkAsRoot(t *testing.T) {
	dir := t.TempDir()
	other := t.TempDir()
	writeSized(t, filepath.Join(other, "keep.txt"), 5)
	link := filepath.Join(dir, "link")
	if err := makeDirLink(other, link); err != nil {
		t.Skipf("cannot make a link here: %v", err)
	}
	if _, err := removeAllFast(context.Background(), link, false, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(link); !os.IsNotExist(err) {
		t.Fatal("the link is still there")
	}
	if _, err := os.Stat(filepath.Join(other, "keep.txt")); err != nil {
		t.Fatal("the link's target lost its files")
	}
}

func TestRemoveAllFastFileAndMissing(t *testing.T) {
	dir := t.TempDir()
	f := filepath.Join(dir, "f.txt")
	writeSized(t, f, 3)
	os.Chmod(f, 0o444)
	if _, err := removeAllFast(context.Background(), f, false, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(f); !os.IsNotExist(err) {
		t.Fatal("file still there")
	}
	if n, err := removeAllFast(context.Background(), filepath.Join(dir, "gone"), false, nil); err != nil || n != 0 {
		t.Fatalf("missing: %d, %v", n, err)
	}
}

func TestRemoveAllFastLongPaths(t *testing.T) {
	root := filepath.Join(t.TempDir(), "deep")
	p := root
	for len(p) < 400 {
		p = filepath.Join(p, strings.Repeat("x", 40))
	}
	if err := os.MkdirAll(p, 0o755); err != nil {
		t.Skipf("no long paths here: %v", err)
	}
	if err := os.WriteFile(filepath.Join(p, "f"), []byte("hi"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := removeAllFast(context.Background(), root, false, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(root); !os.IsNotExist(err) {
		t.Fatal("still there")
	}
}

func TestRemoveAllFastStops(t *testing.T) {
	root := filepath.Join(t.TempDir(), "tree")
	devTree(t, root, 5)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := removeAllFast(ctx, root, false, nil); err != context.Canceled {
		t.Fatalf("err = %v", err)
	}
	if _, err := os.Lstat(filepath.Join(root, "pkg0")); err != nil {
		t.Fatal("removed after stopping")
	}
}
