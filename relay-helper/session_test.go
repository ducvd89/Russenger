package main

import (
	"errors"
	"testing"

	"go.mau.fi/mautrix-meta/pkg/messagix/httpclient"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
)

func TestParseSessionCookiesRequiresUnambiguousIdentity(t *testing.T) {
	for _, input := range []string{
		"other_c_user=123; xs=session",
		"c_user=0; xs=session",
		"c_user=9223372036854775808; xs=session",
		"c_user=123; other_xs=session",
		"c_user=123; xs=",
		"c_user=123; c_user=456; xs=session",
		"c_user=123; xs=session; xs=another",
	} {
		if _, err := parseSessionCookies(input, types.Facebook); !errors.Is(err, httpclient.ErrTokenInvalidated) {
			t.Errorf("parse session %q: want invalid session error, got %v", input, err)
		}
	}
	c, err := parseSessionCookies("datr=browser; c_user=123; xs=token=value", types.Facebook)
	if err != nil || c.GetUserID() != 123 {
		t.Fatalf("valid cookies rejected: %v", err)
	}
}

func TestAuthenticatedAccountRequiresServerAccountAndProfile(t *testing.T) {
	for _, tc := range []struct {
		name      string
		viewer    string
		profile   string
		presented int64
		current   int64
	}{
		{"logged out", "0", "0", 123, 123},
		{"missing bootstrap", "", "", 123, 123},
		{"different account", "456", "456", 123, 123},
		{"different profile", "123", "456", 123, 123},
		{"session changed in response", "123", "123", 123, 456},
		{"different presented id", "123", "123", 456, 123},
	} {
		t.Run(tc.name, func(t *testing.T) {
			viewer := &types.CurrentUserInitialData{AccountID: tc.viewer, UserID: tc.profile}
			if account, err := authenticatedAccount(viewer, tc.presented, tc.current); account != 0 || !errors.Is(err, httpclient.ErrTokenInvalidated) {
				t.Fatalf("unexpected verification result: account=%d error=%v", account, err)
			}
		})
	}
	viewer := &types.CurrentUserInitialData{AccountID: "123", UserID: "123"}
	if account, err := authenticatedAccount(viewer, 123, 123); account != 123 || err != nil {
		t.Fatalf("valid account rejected: account=%d error=%v", account, err)
	}
}
