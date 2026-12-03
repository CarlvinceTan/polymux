//go:build darwin

package evals

import (
	"fmt"
	"os"
	"regexp"
	"slices"
	"strings"
	"testing"
)

type fixtureSigner struct {
	hash, team string
}

func localFixtureSigner(t *testing.T) fixtureSigner {
	t.Helper()
	const variable = "POLYMUX_TEST_SIGN_IDENTITY"
	identity := os.Getenv(variable)
	if identity == "" {
		return fixtureSigner{}
	}
	// Resolve an exact name or SHA-1 to a single local Developer ID Application certificate.
	line := regexp.MustCompile(`(?m)^\s*\d+\)\s+([0-9A-Fa-f]{40}) "(Developer ID Application: .+ \(([A-Z0-9]{10})\))"\s*$`)
	var signer fixtureSigner
	for _, match := range line.FindAllStringSubmatch(hostCommand(t, "/usr/bin/security", "find-identity", "-v", "-p", "codesigning"), -1) {
		if identity != match[2] && !strings.EqualFold(identity, match[1]) {
			continue
		}
		candidate := fixtureSigner{hash: match[1], team: match[3]}
		if signer.hash != "" && signer != candidate {
			t.Fatalf("%s matches multiple Developer ID Application identities; use the certificate SHA-1", variable)
		}
		signer = candidate
	}
	if signer.hash == "" {
		t.Fatalf("%s must be the full name or certificate SHA-1 of a valid local Developer ID Application identity", variable)
	}
	return signer
}

func (signer fixtureSigner) verify(t *testing.T, file string) {
	t.Helper()
	args := []string{"--verify", "--strict", "--all-architectures"}
	if signer.hash != "" {
		const developerID = `=anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists`
		requirement := fmt.Sprintf(`%s and certificate leaf = H"%s" and certificate leaf[subject.OU] = "%s"`,
			developerID, signer.hash, signer.team)
		args = append(args, "-R", requirement)
	}
	hostCommand(t, "/usr/bin/codesign", append(args, file)...)
	if signer.hash != "" {
		info := hostCommand(t, "/usr/bin/codesign", "--display", "--verbose=4", file)
		if !slices.Contains(strings.Split(info, "\n"), "TeamIdentifier="+signer.team) {
			t.Fatalf("%s: expected TeamIdentifier %s:\n%s", file, signer.team, info)
		}
	}
}
