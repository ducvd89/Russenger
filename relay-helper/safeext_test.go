package main

import "testing"

func TestSafeExt(t *testing.T) {
	for in, want := range map[string]string{"PDF": "pdf", "mp4": "mp4", "": "bin", "a:b": "bin", "x\\y": "bin", "../e": "bin", "averyveryverylongext": "bin"} {
		if got := safeExt(in); got != want {
			t.Errorf("safeExt(%q) = %q, want %q", in, got, want)
		}
	}
}
