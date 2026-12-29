package cron

import (
	"strings"
	"testing"
	"time"
)

func TestParseScheduleStandardAndNextAfter(t *testing.T) {
	loc := time.UTC

	t.Run("every 15 minutes", func(t *testing.T) {
		sched, err := ParseSchedule("*/15 * * * *")
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		from := time.Date(2026, 12, 28, 10, 7, 45, 0, loc)
		got, err := sched.NextAfter(from)
		if err != nil {
			t.Fatalf("NextAfter failed: %v", err)
		}
		want := time.Date(2026, 12, 28, 10, 15, 0, 0, loc)
		if !got.Equal(want) {
			t.Fatalf("got %s, want %s", got, want)
		}
	})

	t.Run("daily at 03:00", func(t *testing.T) {
		sched, err := ParseSchedule("0 3 * * *")
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		// Exact fire minute must advance to the next day.
		from := time.Date(2026, 12, 28, 3, 0, 0, 0, loc)
		got, err := sched.NextAfter(from)
		if err != nil {
			t.Fatalf("NextAfter failed: %v", err)
		}
		want := time.Date(2026, 12, 29, 3, 0, 0, 0, loc)
		if !got.Equal(want) {
			t.Fatalf("got %s, want %s", got, want)
		}
	})

	t.Run("leap year feb 29", func(t *testing.T) {
		sched, err := ParseSchedule("0 0 29 2 *")
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		from := time.Date(2026, 3, 1, 0, 0, 0, 0, loc)
		got, err := sched.NextAfter(from)
		if err != nil {
			t.Fatalf("NextAfter failed: %v", err)
		}
		want := time.Date(2028, 2, 29, 0, 0, 0, 0, loc)
		if !got.Equal(want) {
			t.Fatalf("got %s, want %s", got, want)
		}
	})

	t.Run("vixie union semantics for dom and dow", func(t *testing.T) {
		// 2026-12-01 is Tuesday. Mondays are 7, 14, 21, 28; 15th is Tuesday.
		runs, err := PreviewSchedule("0 9 15 * 1", time.Date(2026, 12, 1, 0, 0, 0, 0, loc), 4)
		if err != nil {
			t.Fatalf("PreviewSchedule failed: %v", err)
		}
		wants := []time.Time{
			time.Date(2026, 12, 7, 9, 0, 0, 0, loc),
			time.Date(2026, 12, 14, 9, 0, 0, 0, loc),
			time.Date(2026, 12, 15, 9, 0, 0, 0, loc),
			time.Date(2026, 12, 21, 9, 0, 0, 0, loc),
		}
		if len(runs) != len(wants) {
			t.Fatalf("got %d runs, want %d: %v", len(runs), len(wants), runs)
		}
		for i, want := range wants {
			if !runs[i].Equal(want) {
				t.Fatalf("run[%d] = %s, want %s", i, runs[i], want)
			}
		}
	})

	t.Run("sunday 0 and 7 equivalence", func(t *testing.T) {
		s0, err := ParseSchedule("0 0 * * 0")
		if err != nil {
			t.Fatalf("parse 0 failed: %v", err)
		}
		s7, err := ParseSchedule("0 0 * * 7")
		if err != nil {
			t.Fatalf("parse 7 failed: %v", err)
		}
		from := time.Date(2026, 12, 28, 0, 0, 0, 0, loc) // Monday
		next0, err := s0.NextAfter(from)
		if err != nil {
			t.Fatalf("next0 failed: %v", err)
		}
		next7, err := s7.NextAfter(from)
		if err != nil {
			t.Fatalf("next7 failed: %v", err)
		}
		want := time.Date(2027, 1, 3, 0, 0, 0, 0, loc)
		if !next0.Equal(want) || !next7.Equal(want) {
			t.Fatalf("next0=%s next7=%s want=%s", next0, next7, want)
		}
	})

	t.Run("lists ranges and steps", func(t *testing.T) {
		runs, err := PreviewSchedule("5,10-20/5 8-9 * 12 5-7", time.Date(2026, 12, 18, 8, 6, 0, 0, loc), 4)
		if err != nil {
			t.Fatalf("PreviewSchedule failed: %v", err)
		}
		wants := []time.Time{
			time.Date(2026, 12, 18, 8, 10, 0, 0, loc),
			time.Date(2026, 12, 18, 8, 15, 0, 0, loc),
			time.Date(2026, 12, 18, 8, 20, 0, 0, loc),
			time.Date(2026, 12, 18, 9, 5, 0, 0, loc),
		}
		if len(runs) != len(wants) {
			t.Fatalf("got %d runs, want %d", len(runs), len(wants))
		}
		for i, want := range wants {
			if !runs[i].Equal(want) {
				t.Fatalf("run[%d] = %s, want %s", i, runs[i], want)
			}
		}
	})
}

func TestParseScheduleRejections(t *testing.T) {
	t.Run("never firing date feb 31 bounded to 5 years", func(t *testing.T) {
		sched, err := ParseSchedule("0 0 31 2 *")
		if err != nil {
			// If parser itself rejects impossible dates, verify clear error message.
			if !strings.Contains(err.Error(), "5 年") {
				t.Fatalf("unexpected error for 0 0 31 2 *: %v", err)
			}
			return
		}
		start := time.Now()
		_, err = sched.NextAfter(time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC))
		if err == nil {
			t.Fatal("expected error for 0 0 31 2 *, got nil")
		}
		if !strings.Contains(err.Error(), "该定时规则在未来 5 年内无有效触发时间") {
			t.Fatalf("unexpected error: %v", err)
		}
		if time.Since(start) > time.Second {
			t.Fatalf("bounded scan took too long: %s", time.Since(start))
		}
		if _, err := PreviewSchedule("0 0 31 2 *", time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC), 3); err == nil {
			t.Fatal("expected PreviewSchedule error for 0 0 31 2 *")
		}
	})

	cases := []struct {
		name string
		expr string
	}{
		{"empty", ""},
		{"whitespace only", "   "},
		{"six fields", "0 0 12 * * *"},
		{"four fields", "0 12 * *"},
		{"step zero", "*/0 * * * *"},
		{"range step zero", "0-10/0 * * * *"},
		{"minute out of range", "60 * * * *"},
		{"hour out of range", "0 24 * * *"},
		{"dom zero", "0 0 0 * *"},
		{"dom out of range", "0 0 32 * *"},
		{"month zero", "0 0 * 0 *"},
		{"month out of range", "0 0 * 13 *"},
		{"dow out of range", "0 0 * * 8"},
		{"reversed range", "10-5 * * * *"},
		{"trailing comma", "0, * * * *"},
		{"double slash", "*/2/3 * * * *"},
		{"non numeric", "abc * * * *"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := ParseSchedule(tc.expr); err == nil {
				t.Fatalf("expected error for %q, got nil", tc.expr)
			}
		})
	}
}

func TestParseScheduleDSTSpringForward(t *testing.T) {
	ny, err := time.LoadLocation("America/New_York")
	if err != nil {
		t.Fatalf("LoadLocation America/New_York failed: %v", err)
	}

	t.Run("0 3 * * * crosses spring forward without looping", func(t *testing.T) {
		sched, err := ParseSchedule("0 3 * * *")
		if err != nil {
			t.Fatalf("ParseSchedule failed: %v", err)
		}
		// 2026-03-08 02:00 does not exist in America/New_York (01:59 EST -> 03:00 EDT).
		from := time.Date(2026, 3, 8, 1, 30, 0, 0, ny)
		got, err := sched.NextAfter(from)
		if err != nil {
			t.Fatalf("NextAfter failed: %v", err)
		}
		want := time.Date(2026, 3, 8, 3, 0, 0, 0, ny)
		if !got.Equal(want) {
			t.Fatalf("got %s, want %s", got, want)
		}
	})

	t.Run("0 2 * * * skips nonexistent 02:00 to next day", func(t *testing.T) {
		runs, err := PreviewSchedule("0 2 * * *", time.Date(2026, 3, 8, 0, 30, 0, 0, ny), 2)
		if err != nil {
			t.Fatalf("PreviewSchedule failed: %v", err)
		}
		wants := []time.Time{
			time.Date(2026, 3, 9, 2, 0, 0, 0, ny),
			time.Date(2026, 3, 10, 2, 0, 0, 0, ny),
		}
		if len(runs) != len(wants) || !runs[0].Equal(wants[0]) || !runs[1].Equal(wants[1]) {
			t.Fatalf("got %v, want %v", runs, wants)
		}
	})
}

func TestParseScheduleDOWStepAndSevenSemantics(t *testing.T) {
	bitMaskOf := func(days ...uint8) uint8 {
		var mask uint8
		for _, d := range days {
			mask |= 1 << d
		}
		return mask
	}

	cases := []struct {
		name string
		expr string
		want uint8
	}{
		{"1/2 excludes sunday", "0 0 * * 1/2", bitMaskOf(1, 3, 5)},
		{"5/2 excludes sunday", "0 0 * * 5/2", bitMaskOf(5)},
		{"6/1 excludes sunday", "0 0 * * 6/1", bitMaskOf(6)},
		{"7/2 normalizes 7 to 0", "0 0 * * 7/2", bitMaskOf(0, 2, 4, 6)},
		{"0/2 matches 7/2", "0 0 * * 0/2", bitMaskOf(0, 2, 4, 6)},
		{"explicit 7 is sunday", "0 0 * * 7", bitMaskOf(0)},
		{"explicit 0-7 is full week", "0 0 * * 0-7", bitMaskOf(0, 1, 2, 3, 4, 5, 6)},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			sched, err := ParseSchedule(tc.expr)
			if err != nil {
				t.Fatalf("ParseSchedule(%q) failed: %v", tc.expr, err)
			}
			if sched.dow != tc.want {
				t.Fatalf("ParseSchedule(%q).dow = %07b, want %07b", tc.expr, sched.dow, tc.want)
			}
		})
	}
}

func TestVixieSteppedDayWildcard(t *testing.T) {
	from := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC)
	for rule, day := range map[string]int{"0 9 */1 * 1": 7, "0 9 */2 * 1": 7, "0 9 3 * */2": 3, "0 9 2 * 1": 2, "0 9 * * 5/2": 4, "0 9 * * 7/2": 1} {
		times, err := PreviewSchedule(rule, from, 1)
		if err != nil || times[0].Day() != day {
			t.Errorf("%s 得到 %v，预期 %d 日，%v", rule, times, day, err)
		}
	}
}
