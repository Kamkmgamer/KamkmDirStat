package main

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestMain(m *testing.M) {
	// Tests never touch the real settings folder, and remove in place unless they test
	// moving folders aside.
	dir, err := os.MkdirTemp("", "kamkm-settings-")
	if err != nil {
		panic(err)
	}
	settingsDir = func() (string, error) { return dir, nil }
	detachFolders = false
	code := m.Run()
	os.RemoveAll(dir)
	os.Exit(code)
}

func useDetach(t *testing.T) {
	useSettingsDir(t)
	detachFolders = true
	t.Cleanup(func() {
		waitDetached()
		detachFolders = false
	})
}

func TestClearTargetMovesFolderAsideAndDeletesIt(t *testing.T) {
	useDetach(t)
	root := t.TempDir()
	nm := filepath.Join(root, "p", "node_modules")
	devTree(t, nm, 5)
	freed, err := clearTarget(context.Background(), []string{root}, cleanTarget{kind: removePath, path: nm, size: 99}, nil)
	if err != nil || freed != 99 {
		t.Fatalf("freed %d, %v", freed, err)
	}
	if _, err := os.Lstat(nm); !os.IsNotExist(err) {
		t.Fatal("node_modules is still in place")
	}
	waitDetached()
	left, _ := os.ReadDir(filepath.Join(root, "p"))
	if len(left) != 0 {
		t.Fatalf("left behind: %v", left)
	}
	if l := readDetachedList(); len(l) != 0 {
		t.Fatalf("still listed: %v", l)
	}
}

func TestDetachResumesListedFolders(t *testing.T) {
	useDetach(t)
	root := t.TempDir()
	aside := filepath.Join(root, detachPrefix+"node_modules-0011")
	devTree(t, aside, 2)
	other := filepath.Join(root, "not-ours")
	writeSized(t, filepath.Join(other, "keep.txt"), 3)
	for _, p := range []string{aside, other, filepath.Join(root, detachPrefix+"gone-22")} {
		if err := editDetachedList(p, true); err != nil {
			t.Fatal(err)
		}
	}
	// A folder without the marking name is never taken from the list.
	if l := readDetachedList(); len(l) != 2 || strings.Contains(strings.Join(l, "|"), "not-ours") {
		t.Fatalf("list: %v", l)
	}
	resumeDetached()
	waitDetached()
	if _, err := os.Lstat(aside); !os.IsNotExist(err) {
		t.Fatal("the folder moved aside was not deleted")
	}
	if _, err := os.Stat(filepath.Join(other, "keep.txt")); err != nil {
		t.Fatal("a folder not ours was deleted")
	}
	if l := readDetachedList(); len(l) != 0 {
		t.Fatalf("still listed: %v", l)
	}
}

func TestDetachLeavesFilesAndLinks(t *testing.T) {
	useDetach(t)
	root := t.TempDir()
	f := filepath.Join(root, "file.bin")
	writeSized(t, f, 3)
	if removeDetached(f) {
		t.Fatal("a file was moved aside")
	}
	other := t.TempDir()
	link := filepath.Join(root, "link")
	if makeDirLink(other, link) == nil && removeDetached(link) {
		t.Fatal("a link was moved aside")
	}
}
