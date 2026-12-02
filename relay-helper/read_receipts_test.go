package main

import (
	"context"
	"reflect"
	"testing"
)

func TestReadReceiptIDsKeepParticipantsSeparate(t *testing.T) {
	messages := []any{
		[]any{"first", "alice"},
		[]any{"second", "bob"},
		[]any{"first#1", "alice"},
		[]any{"third", "alice"},
	}
	receipts := readReceiptIDs(messages)
	for sender, ids := range receipts {
		receipts[sender] = cleanMessageIDs(ids)
	}
	want := map[string][]string{
		"alice": {"first", "third"},
		"bob":   {"second"},
	}
	if !reflect.DeepEqual(receipts, want) {
		t.Fatalf("read receipts = %v, want %v", receipts, want)
	}
}

func TestReadReceiptFailsWhileDisconnected(t *testing.T) {
	for _, thread := range []string{"123", "e:123"} {
		if err := markReadServer(context.Background(), thread, map[string][]string{"456": {"message"}}, 1000); err == nil {
			t.Fatalf("read receipt for %s succeeded without a connection", thread)
		}
		if getThreadWatermark(thread).readUpTo != 0 {
			t.Fatalf("failed read receipt advanced the watermark for %s", thread)
		}
	}
}
