package database

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strings"
	"time"

	"elysian/server/internal/shared"
)

// MySQL/MariaDB 实例内的管理操作：就绪等待与「建库 + 专属用户 + 授权」。官方镜像初始化时
// 会先起一个只监听 socket 的临时实例，所以一律经容器内回环 TCP 连接：初始化完成前连接
// 被拒绝，不会把建库写到临时实例上。

const (
	// mysqlReadyTimeout 是等待实例可登录的上限；mysqlReadyPause 是两次探测的间隔。
	mysqlReadyTimeout = 120 * time.Second
	mysqlReadyPause   = 2 * time.Second
	// mysqlCommandTimeout 是单条管理命令的执行上限。
	mysqlCommandTimeout = 30 * time.Second
	// Older MariaDB images may ship only mysql. Select the executable before
	// attempting a login or write so a failed command is never dispatched twice.
	mariaDBClientShell = `if command -v mariadb >/dev/null 2>&1; then exec mariadb "$@"; fi; exec mysql "$@"`
	// SQL containing passwords goes through stdin, so it never becomes a
	// client process argument visible through /proc.
	mysqlAdminShell = `printf '%s' "$MYSQL_SCRIPT" | "$@" -u"$MYSQL_ADMIN_USER"`
)

var (
	logicalDatabasePattern = regexp.MustCompile(`^[A-Za-z][A-Za-z0-9_]{0,63}$`)
	logicalUserPattern     = regexp.MustCompile(`^[A-Za-z][A-Za-z0-9_]{0,31}$`)
	mysqlNativeGrantHash   = regexp.MustCompile(`^'\*[a-fA-F0-9]{40}'$`)
)

// logicalPlan 是一次逻辑库创建的完整意图：标识符已校验，密码由调用方生成。
type logicalPlan struct {
	database string
	username string
	password string
}

// validateLogicalDatabase 校验逻辑库名：只能使用字母、数字和下划线，以字母开头，不超过 64 字符。
func validateLogicalDatabase(name string) error {
	if !logicalDatabasePattern.MatchString(name) {
		return shared.InvalidRequest("数据库名只能使用英文字母、数字和下划线，须以字母开头且不超过 64 个字符")
	}
	return nil
}

// validateSchemaDatabase 在格式校验之外拒绝系统库名：用它建库并授权，等于把授权表交给新用户。
// 只适用于 MySQL／MariaDB 的库；Redis 的 key 前缀不受此限。
func validateSchemaDatabase(name string) error {
	if err := validateLogicalDatabase(name); err != nil {
		return err
	}
	switch strings.ToLower(name) {
	case "mysql", "sys", "information_schema", "performance_schema":
		return shared.InvalidRequest("数据库名不能使用系统保留库（mysql、sys、information_schema、performance_schema）")
	}
	return nil
}

// validateLogicalUser 校验专属用户名，并拒绝管理员账号与系统保留账号。
func validateLogicalUser(name, adminUsername string) error {
	if !logicalUserPattern.MatchString(name) {
		return shared.InvalidRequest("数据库用户名只能使用英文字母、数字和下划线，须以字母开头且不超过 32 个字符")
	}
	lower := strings.ToLower(name)
	if lower == "root" || name == adminUsername || strings.HasPrefix(lower, "mysql.") || strings.HasPrefix(lower, "mariadb.") {
		return shared.InvalidRequest("数据库用户名不能是管理员或系统保留账号")
	}
	return nil
}

// defaultLogicalUsername 由库名推导缺省的专属用户名，保持在 MySQL 的 32 字符上限内。
func defaultLogicalUsername(database string) string {
	if name := database + "_user"; len(name) <= 32 {
		return name
	}
	return "u_" + database[:30]
}

func mysqlAdminEnv(admin databaseSecret) []string { return []string{"MYSQL_PWD=" + admin.Password} }

func mysqlClientArgs(engine, address string, options ...string) []string {
	client := []string{"mysql"}
	if engine == engineMariaDB {
		client = []string{"sh", "-c", mariaDBClientShell, "elysian-sql"}
	}
	client = append(client, "--protocol=TCP", "-h"+address, "-P3306", "--batch", "--raw", "--skip-column-names")
	return append(client, options...)
}

func (d *dockerAPI) mysqlQuery(ctx context.Context, target adminTarget, address, query string) (adminResult, error) {
	return d.exec(ctx, adminExec{
		containerID: target.containerID,
		argv:        mysqlClientArgs(target.engine, address, "-u"+target.admin.Username, "--connect-timeout=5", "-e", query),
		env:         mysqlAdminEnv(target.admin),
		timeout:     mysqlCommandTimeout,
	})
}

func (d *dockerAPI) mysqlWrite(ctx context.Context, target adminTarget, stage, script string) (adminResult, error) {
	return d.exec(ctx, adminExec{
		containerID: target.containerID,
		argv:        append([]string{"sh", "-c", mysqlAdminShell, "elysian-sql-write"}, mysqlClientArgs(target.engine, "127.0.0.1")...),
		env:         append(mysqlAdminEnv(target.admin), "MYSQL_ADMIN_USER="+target.admin.Username, "MYSQL_SCRIPT="+script),
		timeout:     mysqlCommandTimeout, writeStep: stage, firstWrite: true,
	})
}

// waitMySQLReady 等到管理端口可登录；超过限定时间仍未就绪时报错。
func (d *dockerAPI) waitMySQLReady(ctx context.Context, target adminTarget) error {
	deadline := d.now().Add(mysqlReadyTimeout)
	for {
		ready, err := d.mysqlReady(ctx, target)
		if err != nil {
			return err
		}
		if ready {
			return nil
		}
		if !d.now().Before(deadline) {
			return errors.New("数据库实例在限定时间内未就绪")
		}
		if err := d.sleep(ctx, mysqlReadyPause); err != nil {
			return err
		}
	}
}

// mysqlReady 用容器内回环 TCP 做一次管理登录探测。
func (d *dockerAPI) mysqlReady(ctx context.Context, target adminTarget) (bool, error) {
	result, err := d.mysqlQuery(ctx, target, "127.0.0.1", "SELECT 1")
	if err != nil {
		return false, err
	}
	if result.exitCode == 127 {
		return false, errors.New("容器内缺少数据库客户端")
	}
	return result.exitCode == 0 && strings.TrimSpace(result.stdout) == "1", nil
}

// createMySQLLogical 幂等地建库、建专属用户并授权，再回读库、用户与授权确认。登记先于
// 执行，所以重试会落到同名对象上：库保持不动，用户密码被对齐到登记值。
func (d *dockerAPI) createMySQLLogical(ctx context.Context, target adminTarget, plan logicalPlan) error {
	admin := target.admin
	if err := validateSchemaDatabase(plan.database); err != nil {
		return err
	}
	if err := validateLogicalUser(plan.username, admin.Username); err != nil {
		return err
	}
	grantDatabase, err := d.mysqlGrantDatabase(ctx, target, plan.database)
	if err != nil {
		return &logicalPreflightError{err}
	}
	script := fmt.Sprintf(
		"CREATE DATABASE IF NOT EXISTS `%s`; CREATE USER IF NOT EXISTS '%s'@'%%' IDENTIFIED BY '%s'; ALTER USER '%s'@'%%' IDENTIFIED BY '%s'; GRANT ALL PRIVILEGES ON `%s`.* TO '%s'@'%%'; "+
			"SELECT CONCAT((SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE BINARY SCHEMA_NAME='%s'), ':', (SELECT COUNT(*) FROM mysql.user WHERE BINARY User='%s' AND Host='%%')); SHOW GRANTS FOR '%s'@'%%';",
		plan.database, plan.username, plan.password, plan.username, plan.password, grantDatabase, plan.username,
		plan.database, plan.username, plan.username)
	result, err := d.mysqlWrite(ctx, target, "mysql-logical", script)
	if err != nil {
		return err
	}
	confirmed := result.exitCode == 0 && hasLine(result.stdout, "1:1") && exactMySQLGrants(result.stdout, grantDatabase, plan.username)
	if !confirmed {
		return &logicalWriteEndedError{errors.New("数据库或专属用户未得到创建确认")}
	}
	return nil
}

// mysqlGrantDatabase separates a schema identifier from a database-level grant pattern.
func (d *dockerAPI) mysqlGrantDatabase(ctx context.Context, target adminTarget, database string) (string, error) {
	if !strings.Contains(database, "_") {
		return database, nil
	}
	if target.engine == engineMySQL {
		result, err := d.mysqlQuery(ctx, target, "127.0.0.1", "SELECT @@GLOBAL.partial_revokes")
		if err != nil || result.exitCode != 0 {
			return "", errors.New("无法确认 MySQL 库级授权语义")
		}
		switch strings.TrimSpace(result.stdout) {
		case "1":
			return database, nil
		case "0":
		default:
			return "", errors.New("无法确认 MySQL 库级授权语义")
		}
	}
	return strings.ReplaceAll(database, "_", `\_`), nil
}

func exactMySQLGrants(output, database, username string) bool {
	found := false
	for line := range strings.SplitSeq(strings.TrimSpace(output), "\n") {
		line = strings.TrimSpace(line)
		if line == "1:1" {
			continue
		}
		// Both clients quote account names, using different quote characters.
		matched := false
		for _, quote := range []string{"'", "`"} {
			account := quote + username + quote + "@" + quote + "%" + quote
			if line == "GRANT ALL PRIVILEGES ON `"+database+"`.* TO "+account {
				found, matched = true, true
				break
			}
			base := "GRANT USAGE ON *.* TO " + account
			hash, hasHash := strings.CutPrefix(line, base+" IDENTIFIED BY PASSWORD ")
			if line == base || hasHash && mysqlNativeGrantHash.MatchString(hash) {
				matched = true
				break
			}
		}
		if !matched {
			return false
		}
	}
	return found
}

// inspectMySQLLogical 只读核对目标库与用户是否已存在：一次管理员查询看存在性；用户存在时再用
// 登记密码做一次登录，判断它是不是面板先前建的。查询里的标识符来自已校验的名字。
func (d *dockerAPI) inspectMySQLLogical(ctx context.Context, target adminTarget, plan logicalPlan) (logicalExistence, error) {
	if err := validateSchemaDatabase(plan.database); err != nil {
		return logicalExistence{}, err
	}
	if err := validateLogicalUser(plan.username, target.admin.Username); err != nil {
		return logicalExistence{}, err
	}
	query := fmt.Sprintf("SELECT CONCAT((SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME='%s'), ':', (SELECT COUNT(*) FROM mysql.user WHERE BINARY User='%s'))", plan.database, plan.username)
	result, err := d.mysqlQuery(ctx, target, "127.0.0.1", query)
	if err != nil {
		return logicalExistence{}, err
	}
	parts := strings.Split(strings.TrimSpace(result.stdout), ":")
	if result.exitCode != 0 || len(parts) != 2 {
		return logicalExistence{}, errors.New("无法核对实例内已有的库与用户")
	}
	existence := logicalExistence{Database: parts[0] != "0", User: parts[1] != "0"}
	if existence.User && plan.password != "" {
		account := target
		account.admin = databaseSecret{Username: plan.username, Password: plan.password}
		login, err := d.mysqlQuery(ctx, account, "127.0.0.1", "SELECT CURRENT_USER()")
		if err != nil {
			return logicalExistence{}, err
		}
		existence.PasswordMatches = login.exitCode == 0 && strings.TrimSpace(login.stdout) == plan.username+"@%"
		if existence.PasswordMatches && existence.Database {
			database, err := d.mysqlGrantDatabase(ctx, target, plan.database)
			if err != nil {
				return logicalExistence{}, err
			}
			query := fmt.Sprintf("SHOW GRANTS FOR '%s'@'%%'", plan.username)
			grants, err := d.mysqlQuery(ctx, target, "127.0.0.1", query)
			if err != nil {
				return logicalExistence{}, err
			}
			existence.PermissionsMatch = grants.exitCode == 0 && exactMySQLGrants(grants.stdout, database, plan.username)
		}
	}
	return existence, nil
}

func hasLine(text, want string) bool {
	for _, line := range strings.Split(text, "\n") {
		if strings.TrimRight(line, "\r") == want {
			return true
		}
	}
	return false
}
