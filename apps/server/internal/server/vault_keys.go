package server

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/providers"
	"github.com/CarlvinceTan/polymux/packages/vault"
)

// The vault password is under its own account (the folder's digest plus /password), apart from
// the data key earlier releases kept for their SQLite vault.
const vaultService = "com.polymux.vault"

// vaultTestKeysEnv names a folder that holds the password file instead of the
// login Keychain, for disposable test servers (Rust reads the same variable).
// Unset, the default path is unchanged.
const vaultTestKeysEnv = "POLYMUX_VAULT_TEST_KEYS"

type hostKeys struct{ Dir string }

// store returns the folder and whether the password lives in a file there.
func (k hostKeys) store() (string, bool) {
	if dir := os.Getenv(vaultTestKeysEnv); dir != "" {
		return dir, true
	}
	return k.Dir, !providers.UseSecurity()
}

func (k hostKeys) Protection() string {
	if runtime.GOOS == "darwin" {
		return "keychain"
	}
	return "owner-only file"
}

func (k hostKeys) account() string {
	dir, _ := filepath.Abs(k.Dir)
	return fmt.Sprintf("%x/password", sha256.Sum256([]byte(dir)))
}

func (k hostKeys) Load() ([]byte, error) {
	if dir, file := k.store(); file {
		path := filepath.Join(dir, "password")
		info, err := os.Lstat(path)
		if err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0077 != 0 {
			return nil, vault.ErrUnavailable
		}
		return os.ReadFile(path)
	}
	data, err := keychain("", "find-generic-password", "-s", vaultService, "-a", k.account(), "-w")
	if err != nil {
		return nil, err
	}
	return hex.DecodeString(strings.TrimSpace(string(data)))
}

func (k hostKeys) Save(key []byte) error {
	if len(key) == 0 || len(key) > 1024 {
		return vault.ErrUnavailable
	}
	dir, file := k.store()
	if !file {
		// The interactive protocol keeps the key out of argv and process listings.
		input := fmt.Sprintf("add-generic-password -U -s %s -a %s -w %s\n", vaultService, k.account(), hex.EncodeToString(key))
		_, err := keychain(input, "-i")
		return err
	}
	if err := os.MkdirAll(dir, 0700); err != nil {
		return err
	}
	if err := os.Chmod(dir, 0700); err != nil {
		return err
	}
	temp, err := os.CreateTemp(dir, ".password-")
	if err != nil {
		return err
	}
	defer os.Remove(temp.Name())
	_, writeErr := temp.Write(key)
	err = errors.Join(writeErr, temp.Sync(), temp.Close())
	if err != nil {
		return err
	}
	return os.Rename(temp.Name(), filepath.Join(dir, "password"))
}

func keychain(input string, args ...string) ([]byte, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	command := exec.CommandContext(ctx, providers.SecurityBin(), args...)
	command.Stdin = strings.NewReader(input)
	data, err := command.Output()
	if err != nil {
		return nil, vault.ErrUnavailable
	}
	return data, nil
}
