package vault

import (
	"context"
	"errors"
	"net/url"
	"slices"
	"strings"
)

var (
	ErrUnbound   = errors.New("vault item has no saved origin")
	ErrOrigin    = errors.New("vault item is bound to another origin")
	ErrFillField = errors.New("the requested vault field is unavailable")
)

// FillFields are the only fields a paired client can receive; "code" is the current TOTP code.
var FillFields = []string{"username", "password", "code"}

// StrictOrigin accepts only a bare origin: HTTPS, or HTTP on localhost or 127.0.0.1, with no
// path, query, fragment or wildcard. It returns the normalized form.
func StrictOrigin(raw string) (string, error) {
	u, err := url.Parse(raw)
	if err != nil || strings.ContainsAny(raw, "*?#@ \\") || u.RawQuery != "" || u.Fragment != "" || (u.Path != "" && u.Path != "/") {
		return "", ErrInvalid
	}
	host := strings.ToLower(u.Hostname())
	if u.Scheme == "http" && host != "localhost" && host != "127.0.0.1" {
		return "", ErrInvalid
	}
	return Origin(raw)
}

// Release gives login fields to a paired client for one exact origin: the entry's own or one of
// its extra origins. There is no registrable-domain matching.
func (s *Store) Release(ctx context.Context, id, origin string, fields []string) (map[string]string, error) {
	want, err := StrictOrigin(origin)
	if err != nil {
		return nil, err
	}
	if len(fields) == 0 || len(fields) > len(FillFields) {
		return nil, ErrInvalid
	}
	for n, field := range fields {
		if !slices.Contains(FillFields, field) || slices.Contains(fields[:n], field) {
			return nil, ErrInvalid
		}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	item, err := s.get(ctx, id)
	if err != nil {
		return nil, err
	}
	bound, err := Origin(item.URL)
	if item.URL == "" || err != nil {
		return nil, ErrUnbound
	}
	if want != bound && !slices.Contains(item.Origins, want) {
		return nil, ErrOrigin
	}
	values := make(map[string]string, len(fields))
	for _, field := range fields {
		if field == "code" {
			otp, err := OTP(item.Fields["totp"], s.now())
			if err != nil {
				return nil, ErrFillField
			}
			values[field] = otp.Code
		} else {
			values[field] = item.Fields[field]
		}
		if values[field] == "" {
			return nil, ErrFillField
		}
	}
	return values, nil
}
