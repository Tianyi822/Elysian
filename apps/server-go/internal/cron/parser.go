package cron

import (
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"
)

const (
	// ErrNoNextRunMessage 当规则在未来 5 年内找不到有效触发时间时返回的错误文案。
	ErrNoNextRunMessage = "该定时规则在未来 5 年内无有效触发时间"
	maxScanYears        = 5
)

// Schedule 是编译后的 5 段 Vixie Cron 位掩码调度规则。
type Schedule struct {
	raw     string
	minute  uint64 // bits 0..59
	hour    uint32 // bits 0..23
	dom     uint32 // bits 1..31
	month   uint16 // bits 1..12
	dow     uint8  // bits 0..6 (7 normalized to 0)
	domWild bool
	dowWild bool
}

// ParseSchedule 解析标准 5 段 Cron 表达式（分 时 日 月 周）。
func ParseSchedule(expr string) (*Schedule, error) {
	trimmed := strings.TrimSpace(expr)
	if trimmed == "" {
		return nil, errors.New("Cron 表达式不能为空")
	}
	fields := strings.Fields(trimmed)
	if len(fields) != 5 {
		return nil, errors.New("Cron 表达式必须包含 5 个字段（分 时 日 月 周）")
	}

	minute, err := parseField(fields[0], 0, 59, false, "分钟")
	if err != nil {
		return nil, err
	}
	hour, err := parseField(fields[1], 0, 23, false, "小时")
	if err != nil {
		return nil, err
	}
	dom, err := parseField(fields[2], 1, 31, false, "日期")
	if err != nil {
		return nil, err
	}
	month, err := parseField(fields[3], 1, 12, false, "月份")
	if err != nil {
		return nil, err
	}
	dow, err := parseField(fields[4], 0, 7, true, "星期")
	if err != nil {
		return nil, err
	}

	return &Schedule{
		raw:     strings.Join(fields, " "),
		minute:  minute,
		hour:    uint32(hour),
		dom:     uint32(dom),
		month:   uint16(month),
		dow:     uint8(dow),
		domWild: strings.HasPrefix(fields[2], "*"),
		dowWild: strings.HasPrefix(fields[4], "*"),
	}, nil
}

// String 返回规范化后的 Cron 表达式文本。
func (s *Schedule) String() string {
	return s.raw
}

// NextAfter 返回严格晚于 from（精确到整分）的下一个触发时间；5 年内无匹配则返回错误。
func (s *Schedule) NextAfter(from time.Time) (time.Time, error) {
	loc := from.Location()
	if loc == nil {
		loc = time.Local
	}
	limit := from.In(loc).AddDate(maxScanYears, 0, 0)
	candidate := from.Truncate(time.Minute).Add(time.Minute).In(loc)

	for !candidate.After(limit) {
		if s.month&(uint16(1)<<uint(candidate.Month())) == 0 {
			candidate = advancePast(candidate, time.Date(candidate.Year(), candidate.Month()+1, 1, 0, 0, 0, 0, loc))
			continue
		}
		if !s.dayMatches(candidate) {
			candidate = advancePast(candidate, time.Date(candidate.Year(), candidate.Month(), candidate.Day()+1, 0, 0, 0, 0, loc))
			continue
		}
		if s.hour&(uint32(1)<<uint(candidate.Hour())) == 0 {
			candidate = advancePast(candidate, time.Date(candidate.Year(), candidate.Month(), candidate.Day(), candidate.Hour()+1, 0, 0, 0, loc))
			continue
		}
		if s.minute&(uint64(1)<<uint(candidate.Minute())) == 0 {
			candidate = candidate.Add(time.Minute)
			continue
		}
		return candidate, nil
	}

	return time.Time{}, errors.New(ErrNoNextRunMessage)
}

// advancePast 确保在夏令时春季跳变（目标墙上时间不存在导致 time.Date 折回）时仍严格向前推进，避免死循环。
func advancePast(current, next time.Time) time.Time {
	if next.After(current) {
		return next
	}
	return current.Add(time.Duration(60-current.Minute()) * time.Minute)
}

func (s *Schedule) dayMatches(t time.Time) bool {
	domMatch := s.dom&(uint32(1)<<uint(t.Day())) != 0
	dowMatch := s.dow&(uint8(1)<<uint(t.Weekday())) != 0
	// 以 * 开头的字段（含 */n）按交集判断，不能忽略步长。
	if s.domWild || s.dowWild {
		return domMatch && dowMatch
	}
	// Vixie 标准语义：日与周均非通配符时取并集。
	return domMatch || dowMatch
}

// PreviewSchedule 解析表达式并计算 now 之后接下来的 count 次触发时间。
func PreviewSchedule(expr string, now time.Time, count int) ([]time.Time, error) {
	sched, err := ParseSchedule(expr)
	if err != nil {
		return nil, err
	}
	if count <= 0 {
		return []time.Time{}, nil
	}
	runs := make([]time.Time, 0, count)
	cursor := now
	for i := 0; i < count; i++ {
		next, err := sched.NextAfter(cursor)
		if err != nil {
			return nil, err
		}
		runs = append(runs, next)
		cursor = next
	}
	return runs, nil
}

func parseField(field string, minVal, maxVal int, isDOW bool, label string) (uint64, error) {
	if field == "" {
		return 0, fmt.Errorf("Cron %s字段不能为空", label)
	}
	parts := strings.Split(field, ",")
	var mask uint64
	for _, part := range parts {
		if part == "" {
			return 0, fmt.Errorf("Cron %s字段存在空项：%q", label, field)
		}
		slashParts := strings.Split(part, "/")
		if len(slashParts) > 2 {
			return 0, fmt.Errorf("Cron %s字段步长语法非法：%q", label, part)
		}
		hasStep := len(slashParts) == 2
		step := 1
		if hasStep {
			parsedStep, err := parseStrictUint(slashParts[1])
			if err != nil || parsedStep < 1 {
				return 0, fmt.Errorf("Cron %s字段步长必须是大于等于 1 的整数：%q", label, part)
			}
			step = parsedStep
		}

		rangePart := slashParts[0]
		var start, end int
		switch {
		case rangePart == "*":
			start, end = minVal, maxVal
		case strings.Contains(rangePart, "-"):
			bounds := strings.Split(rangePart, "-")
			if len(bounds) != 2 {
				return 0, fmt.Errorf("Cron %s字段范围语法非法：%q", label, part)
			}
			var err error
			start, err = parseStrictUint(bounds[0])
			if err != nil || start < minVal || start > maxVal {
				return 0, fmt.Errorf("Cron %s字段起始值超出范围（%d–%d）：%q", label, minVal, maxVal, part)
			}
			end, err = parseStrictUint(bounds[1])
			if err != nil || end < minVal || end > maxVal {
				return 0, fmt.Errorf("Cron %s字段结束值超出范围（%d–%d）：%q", label, minVal, maxVal, part)
			}
			if start > end {
				return 0, fmt.Errorf("Cron %s字段起始值不能大于结束值：%q", label, part)
			}
		default:
			val, err := parseStrictUint(rangePart)
			if err != nil || val < minVal || val > maxVal {
				return 0, fmt.Errorf("Cron %s字段取值超出范围（%d–%d）：%q", label, minVal, maxVal, part)
			}
			if isDOW && hasStep {
				if val == 7 {
					val = 0
				}
				start = val
				end = 6
			} else {
				start = val
				if hasStep {
					end = maxVal
				} else {
					end = val
				}
			}
		}

		for v := start; v <= end; {
			bit := v
			if isDOW && bit == 7 {
				bit = 0
			}
			mask |= uint64(1) << uint(bit)
			if end-v < step {
				break
			}
			v += step
		}
	}
	return mask, nil
}

func parseStrictUint(raw string) (int, error) {
	if raw == "" {
		return 0, errors.New("empty integer")
	}
	for i := 0; i < len(raw); i++ {
		if raw[i] < '0' || raw[i] > '9' {
			return 0, errors.New("non-digit character")
		}
	}
	return strconv.Atoi(raw)
}
