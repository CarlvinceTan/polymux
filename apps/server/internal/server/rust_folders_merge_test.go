package server

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	osexec "os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"slices"
	"syscall"
	"testing"
	"time"
)

func TestRustMergeFolderParity(t *testing.T) {
	probe := os.Getenv("POLYMUX_RUST_MERGE_FOLDERS")
	if probe == "" {
		t.Skip("set POLYMUX_RUST_MERGE_FOLDERS to the Rust adopt_merge_fixture executable")
	}
	for _, fixture := range []struct {
		name    string
		blocked bool
	}{
		{"adopt", false}, {"partially-applied", true},
	} {
		t.Run(fixture.name, func(t *testing.T) {
			goSource, goTarget := seedMergeFolders(t, fixture.blocked)
			rustSource, rustTarget := seedMergeFolders(t, fixture.blocked)
			goErr := adoptFolders(goSource, goTarget)
			if (goErr != nil) != fixture.blocked {
				t.Fatalf("Go adoption: %v", goErr)
			}
			want := folderAdoption{Folders: mergeFolders, Failed: goErr != nil}
			var errno syscall.Errno
			if runtime.GOOS != "windows" && errors.As(goErr, &errno) {
				want.Code = new(int(errno))
			}
			out, err := osexec.CommandContext(t.Context(), probe, rustSource, rustTarget).CombinedOutput()
			if err != nil {
				t.Fatalf("Rust adoption: %v\n%s", err, out)
			}
			var got folderAdoption
			err = json.Unmarshal(out, &got)
			if runtime.GOOS == "windows" {
				got.Code = nil
			}
			if err != nil || !reflect.DeepEqual(want, got) {
				t.Fatalf("Go adoption result %+v; Rust %s: %v", want, out, err)
			}
			for _, roots := range [][2]string{{goSource, rustSource}, {goTarget, rustTarget}} {
				left, right := inspectFolder(t, roots[0]), inspectFolder(t, roots[1])
				if !reflect.DeepEqual(left, right) {
					t.Fatalf("Go tree %+v\nRust tree %+v", left, right)
				}
			}
			assertFolderEffects(t, goSource, goTarget, fixture.blocked)
			t.Log("matched both directory trees, contents, permissions, and skip or partial-failure behavior")
		})
	}
}

type folderAdoption struct {
	Folders []string `json:"folders"`
	Failed  bool     `json:"failed"`
	Code    *int     `json:"code"`
}

func seedMergeFolders(t *testing.T, blocked bool) (string, string) {
	t.Helper()
	source, target := t.TempDir(), t.TempDir()
	put := func(root, name, content string, mode fs.FileMode) {
		t.Helper()
		path := filepath.Join(root, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), mode); err != nil {
			t.Fatal(err)
		}
		stamp := time.Unix(1_740_000_000, 0)
		if err := os.Chtimes(path, stamp, stamp); err != nil {
			t.Fatal(err)
		}
	}
	put(source, "agents/new/nested.txt", "incoming agent", 0600)
	put(source, "agents/shared/incoming.txt", "incoming copy", 0600)
	put(target, "agents/shared/kept.txt", "existing child", 0600)
	put(source, "attachments/new", "incoming attachment", 0700)
	put(source, "attachments/shared", "incoming duplicate", 0600)
	put(source, "drafts/later", "later folder", 0600)
	put(source, "vault/local-state", "not part of a merge copy", 0600)
	if err := os.Mkdir(filepath.Join(source, "skills"), 0700); err != nil {
		t.Fatal(err)
	}
	if blocked {
		put(target, "attachments", "blocks directory creation", 0600)
		return source, target
	}
	put(target, "attachments/shared", "destination wins", 0600)
	if runtime.GOOS != "windows" {
		if err := os.Chmod(filepath.Join(target, "agents"), 0750); err != nil {
			t.Fatal(err)
		}
		put(source, "attachments/kept-link", "must not replace link", 0600)
		if err := os.Symlink("missing", filepath.Join(target, "attachments", "kept-link")); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink("new", filepath.Join(source, "attachments", "incoming-link")); err != nil {
			t.Fatal(err)
		}
	}
	return source, target
}

type folderEntry struct {
	Path     string
	Mode     fs.FileMode
	Content  string
	Link     string
	Modified int64
}

func inspectFolder(t *testing.T, root string) []folderEntry {
	t.Helper()
	var tree []folderEntry
	if err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		relative, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		info, err := entry.Info()
		if err != nil {
			return err
		}
		item := folderEntry{Path: filepath.ToSlash(relative), Mode: info.Mode()}
		switch {
		case info.Mode().IsRegular():
			data, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			item.Content, item.Modified = string(data), info.ModTime().UnixNano()
		case info.Mode()&os.ModeSymlink != 0:
			item.Link, err = os.Readlink(path)
			if err != nil {
				return err
			}
		}
		tree = append(tree, item)
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	return tree
}

func assertFolderEffects(t *testing.T, source, target string, blocked bool) {
	t.Helper()
	have := func(root, path string) bool {
		return slices.ContainsFunc(inspectFolder(t, root), func(entry folderEntry) bool { return entry.Path == path })
	}
	if have(source, "agents/new") || !have(target, "agents/new/nested.txt") ||
		!have(source, "agents/shared/incoming.txt") || have(target, "agents/shared/incoming.txt") ||
		!have(source, "vault/local-state") || have(target, "vault") {
		t.Fatal("fixture did not exercise rename, whole-directory collision, and excluded roots")
	}
	if have(source, "attachments/new") != blocked || have(target, "skills") == blocked ||
		have(target, "drafts/later") == blocked {
		t.Fatal("fixture did not exercise empty directories or partial failure")
	}
}
