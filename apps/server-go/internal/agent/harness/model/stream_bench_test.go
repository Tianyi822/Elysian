package model

import (
	"encoding/json"
	"fmt"
	"testing"
)

func BenchmarkModelStreamChatCompletions64KB(b *testing.B) {
	// 16,384 chunks × 4 bytes = 64 KiB content + reasoning
	chunks := make([]string, 0, 16386)
	for i := range 8192 {
		chunks = append(chunks, fmt.Sprintf(`{"choices":[{"index":0,"delta":{"reasoning_content":"r%03d"}}]}`, i%1000))
	}
	for i := range 8192 {
		chunks = append(chunks, fmt.Sprintf(`{"choices":[{"index":0,"delta":{"content":"c%03d"}}]}`, i%1000))
	}
	chunks = append(chunks, `{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}`, "[DONE]")

	benchmarkModelStream(b, FormatChatCompletions, chunks)
}

func BenchmarkModelStreamAnthropic64KB(b *testing.B) {
	chunks := make([]string, 0, 16392)
	chunks = append(chunks,
		`{"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":10}}}`,
		`{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}`,
	)
	for range 8192 {
		chunks = append(chunks, `{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"abcd"}}`)
	}
	chunks = append(chunks,
		`{"type":"content_block_stop","index":0}`,
		`{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}`,
	)
	for range 8192 {
		chunks = append(chunks, `{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"wxyz"}}`)
	}
	chunks = append(chunks,
		`{"type":"content_block_stop","index":1}`,
		`{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":100}}`,
		`{"type":"message_stop"}`,
	)

	benchmarkModelStream(b, FormatAnthropicMessages, chunks)
}

func benchmarkModelStream(b *testing.B, format string, chunks []string) {
	consume := func() []byte {
		s := streamResponse{format: format, message: map[string]any{"role": "assistant", "content": ""}, openBlock: -1}
		for _, chunk := range chunks {
			if err := s.consume(chunk); err != nil {
				b.Fatal(err)
			}
		}
		body, err := s.body()
		if err != nil {
			b.Fatal(err)
		}
		return body
	}
	var response struct {
		Choices []struct {
			Message struct {
				Content   string
				Reasoning string `json:"reasoning_content"`
			}
		}
		Content []struct{ Text, Thinking string }
	}
	if err := json.Unmarshal(consume(), &response); err != nil {
		b.Fatal(err)
	}
	var content, reasoning int
	for _, choice := range response.Choices {
		content += len(choice.Message.Content)
		reasoning += len(choice.Message.Reasoning)
	}
	for _, block := range response.Content {
		content += len(block.Text)
		reasoning += len(block.Thinking)
	}
	if content != 32<<10 || reasoning != 32<<10 {
		b.Fatalf("输出大小错误：正文 %d，思考 %d", content, reasoning)
	}
	b.SetBytes(int64(content + reasoning))
	b.ReportAllocs()
	for b.Loop() {
		consume()
	}
}
