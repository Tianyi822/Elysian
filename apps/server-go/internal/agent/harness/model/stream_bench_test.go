package model

import (
	"fmt"
	"strings"
	"testing"
)

func BenchmarkModelStreamChatCompletions64KB(b *testing.B) {
	// 16,384 chunks × 4 bytes = 64 KiB content + reasoning
	chunks := make([]string, 0, 8194)
	for i := range 4096 {
		chunks = append(chunks, fmt.Sprintf(`{"choices":[{"index":0,"delta":{"reasoning_content":"r%03d"}}]}`, i%1000))
	}
	for i := range 4096 {
		chunks = append(chunks, fmt.Sprintf(`{"choices":[{"index":0,"delta":{"content":"c%03d"}}]}`, i%1000))
	}
	chunks = append(chunks, `{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}`, "[DONE]")

	b.ReportAllocs()
	b.ResetTimer()
	for b.Loop() {
		s := streamResponse{format: FormatChatCompletions, message: map[string]any{"role": "assistant", "content": ""}, openBlock: -1}
		for _, chunk := range chunks {
			if err := s.consume(chunk); err != nil {
				b.Fatal(err)
			}
		}
		if _, err := s.body(); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkModelStreamAnthropic64KB(b *testing.B) {
	chunks := make([]string, 0, 8200)
	chunks = append(chunks,
		`{"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":10}}}`,
		`{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}`,
	)
	for range 4096 {
		chunks = append(chunks, `{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"abcd"}}`)
	}
	chunks = append(chunks,
		`{"type":"content_block_stop","index":0}`,
		`{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}`,
	)
	for range 4096 {
		chunks = append(chunks, `{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"wxyz"}}`)
	}
	chunks = append(chunks,
		`{"type":"content_block_stop","index":1}`,
		`{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":100}}`,
		`{"type":"message_stop"}`,
	)
	_ = strings.Builder{}

	b.ReportAllocs()
	b.ResetTimer()
	for b.Loop() {
		s := streamResponse{format: FormatAnthropicMessages, message: map[string]any{"role": "assistant", "content": ""}, openBlock: -1}
		for _, chunk := range chunks {
			if err := s.consume(chunk); err != nil {
				b.Fatal(err)
			}
		}
		if _, err := s.body(); err != nil {
			b.Fatal(err)
		}
	}
}
