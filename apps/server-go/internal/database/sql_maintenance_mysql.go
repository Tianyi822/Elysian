package database

import (
	"context"
	"fmt"
	"net"
	"regexp"
	"strings"

	"elysian/server/internal/shared"
)

type mysqlAdminAccount struct {
	Host    string `json:"host"`
	Network bool   `json:"network,omitempty"`
}

var (
	mysqlMaintenanceUser     = regexp.MustCompile(`^[A-Za-z0-9_.$-]{1,32}$`)
	mysqlAccountHost         = regexp.MustCompile(`^[A-Za-z0-9_.:%/-]{1,255}$`)
	mysqlMaintenancePassword = regexp.MustCompile(`^[a-f0-9]{48}$`)
)

func mysqlNetworkAddress(info map[string]any) string {
	networks := obj(field(obj(field(info, "NetworkSettings")), "Networks"))
	for _, name := range networkNames(info) {
		ip := net.ParseIP(asString(field(obj(networks[name]), "IPAddress"))).To4()
		if ip != nil && !ip.IsLoopback() {
			return ip.String()
		}
	}
	return ""
}

func (d *dockerAPI) mysqlMaintenanceQuery(ctx context.Context, target adminTarget, address, query string) (adminResult, error) {
	return d.exec(ctx, adminExec{containerID: target.containerID,
		argv: []string{"mysql", "--protocol=TCP", "-h" + address, "-P3306", "-u" + target.admin.Username, "--connect-timeout=5", "--batch", "--raw", "--skip-column-names", "-e", query},
		env:  mysqlAdminEnv(target.admin), timeout: mysqlCommandTimeout})
}

func (d *dockerAPI) mysqlAdminHost(ctx context.Context, target adminTarget, address string) (string, error) {
	result, err := d.mysqlMaintenanceQuery(ctx, target, address, "SELECT CURRENT_USER()")
	if err != nil {
		return "", shared.Conflict("无法核验数据库管理员登录")
	}
	if result.exitCode != 0 {
		return "", nil
	}
	host, ok := strings.CutPrefix(strings.TrimSpace(result.stdout), target.admin.Username+"@")
	if !ok || !mysqlAccountHost.MatchString(host) {
		return "", shared.Conflict("管理员账号与登记身份不一致")
	}
	return host, nil
}

func (d *dockerAPI) prepareSQLMaintenance(ctx context.Context, target adminTarget, managed bool, info map[string]any, intent sqlMaintenanceView, logical logicalDatabaseRecord) (*sqlMaintenance, error) {
	operation := &sqlMaintenance{sqlMaintenanceView: intent}
	if intent.Action == sqlResetPassword {
		operation.Password = generateLogicalPassword()
	}
	if intent.LogicalID != "" {
		if intent.Action == sqlDeleteDatabase {
			database, user, err := d.mysqlLogicalPresence(ctx, target, logical)
			if err != nil {
				return nil, err
			}
			if !database && !user {
				return operation, nil
			}
		}
		if err := d.verifyMySQLDedicatedAccount(ctx, target, logical, logical.Users[0].Password); err != nil {
			return nil, err
		}
		return operation, nil
	}
	if !mysqlMaintenanceUser.MatchString(target.admin.Username) {
		return nil, shared.Conflict("无法识别已登记的管理员账号")
	}
	host, err := d.mysqlAdminHost(ctx, target, "127.0.0.1")
	if err != nil || host == "" {
		return nil, shared.Conflict("无法用登记凭据核验数据库管理员")
	}
	operation.Accounts = []mysqlAdminAccount{{Host: host}}
	// Official managed images can initialize a second root account for TCP
	// access on the container network. Rotate it only after proving that it
	// authenticates with the same registered credential.
	if address := mysqlNetworkAddress(info); managed && address != "" {
		networkHost, err := d.mysqlAdminHost(ctx, target, address)
		if err != nil {
			return nil, err
		}
		if networkHost != "" {
			operation.Accounts = append(operation.Accounts, mysqlAdminAccount{Host: networkHost, Network: true})
		}
	}
	return operation, nil
}

func (d *dockerAPI) mysqlMaintenanceWrite(ctx context.Context, target adminTarget, sql string) error {
	result, err := d.exec(ctx, adminExec{containerID: target.containerID,
		argv:    []string{"sh", "-c", mysqlAdminShell},
		env:     append(mysqlAdminEnv(target.admin), "MYSQL_ADMIN_USER="+target.admin.Username, "MYSQL_SCRIPT="+sql),
		timeout: mysqlCommandTimeout, writeStep: "mysql-maintenance", firstWrite: true})
	if err != nil || result.exitCode != 0 {
		return shared.Conflict("数据库操作结果尚未确认，请重试核实")
	}
	return nil
}

func (d *dockerAPI) resetMySQLAdmin(ctx context.Context, target adminTarget, info map[string]any, operation *sqlMaintenance) error {
	if !mysqlMaintenancePassword.MatchString(operation.Password) || !mysqlMaintenanceUser.MatchString(target.admin.Username) ||
		len(operation.Accounts) == 0 || operation.Accounts[0].Network {
		return shared.Conflict("无法核对管理员密码重设登记")
	}
	replacement := target
	replacement.admin.Password = operation.Password
	writer := target
	address := mysqlNetworkAddress(info)
	changes := make(map[string]struct{}, len(operation.Accounts))
	for _, account := range operation.Accounts {
		host := "127.0.0.1"
		if account.Network {
			host = address
		}
		if host == "" || !mysqlAccountHost.MatchString(account.Host) {
			return shared.Conflict("无法核实原管理员连接地址")
		}
		current, err := d.mysqlAdminHost(ctx, replacement, host)
		if err != nil {
			return err
		}
		if current == account.Host {
			if !account.Network {
				writer = replacement
			}
			continue
		}
		current, err = d.mysqlAdminHost(ctx, target, host)
		if err != nil || current != account.Host {
			return shared.Conflict("无法核实原管理员账号或新密码")
		}
		changes[account.Host] = struct{}{}
	}
	if len(changes) == 0 {
		return nil
	}
	clauses := make([]string, 0, len(changes))
	for _, account := range operation.Accounts {
		if _, ok := changes[account.Host]; ok {
			clauses = append(clauses, fmt.Sprintf("'%s'@'%s' IDENTIFIED BY '%s'", target.admin.Username, account.Host, operation.Password))
			delete(changes, account.Host)
		}
	}
	if err := d.mysqlMaintenanceWrite(ctx, writer, "ALTER USER "+strings.Join(clauses, ", ")+";"); err != nil {
		return err
	}
	for _, account := range operation.Accounts {
		host := "127.0.0.1"
		if account.Network {
			host = address
		}
		if found, err := d.mysqlAdminHost(ctx, replacement, host); err != nil || found != account.Host {
			return shared.Conflict("新管理员密码尚未核实，请重试核实")
		}
	}
	return nil
}

func (d *dockerAPI) verifyMySQLDedicatedAccount(ctx context.Context, target adminTarget, logical logicalDatabaseRecord, password string) error {
	user := logical.Users[0]
	if validateSchemaDatabase(logical.Name) != nil || validateLogicalUser(user.Username, target.admin.Username) != nil {
		return shared.Conflict("不能操作系统库或管理员账号")
	}
	account := target
	account.admin = databaseSecret{Username: user.Username, Password: password}
	host, err := d.mysqlAdminHost(ctx, account, "127.0.0.1")
	if err != nil || host != "%" {
		return shared.Conflict("无法核验已登记的专属账号")
	}
	grant, err := d.mysqlGrantDatabase(ctx, target, logical.Name)
	if err != nil {
		return err
	}
	result, err := d.mysqlMaintenanceQuery(ctx, target, "127.0.0.1", fmt.Sprintf("SHOW GRANTS FOR '%s'@'%%'", user.Username))
	if err != nil || result.exitCode != 0 || !exactMySQLGrants(result.stdout, grant, user.Username) {
		return shared.Conflict("账号的授权与专属数据库登记不一致")
	}
	return nil
}

func (d *dockerAPI) mysqlLogicalPresence(ctx context.Context, target adminTarget, logical logicalDatabaseRecord) (bool, bool, error) {
	result, err := d.mysqlMaintenanceQuery(ctx, target, "127.0.0.1", fmt.Sprintf("SELECT CONCAT((SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE BINARY SCHEMA_NAME='%s'), ':', (SELECT COUNT(*) FROM mysql.user WHERE BINARY User='%s' AND Host='%%'))", logical.Name, logical.Users[0].Username))
	if err != nil || result.exitCode != 0 {
		return false, false, shared.Conflict("无法回读原数据库和专属账号")
	}
	database, user, ok := strings.Cut(strings.TrimSpace(result.stdout), ":")
	if !ok || (database != "0" && database != "1") || (user != "0" && user != "1") {
		return false, false, shared.Conflict("数据库或专属账号身份不唯一")
	}
	return database == "1", user == "1", nil
}

func (d *dockerAPI) maintainMySQLLogical(ctx context.Context, target adminTarget, logical logicalDatabaseRecord, operation *sqlMaintenance) error {
	database, user, err := d.mysqlLogicalPresence(ctx, target, logical)
	if err != nil {
		return err
	}
	account := logical.Users[0]
	if operation.Action == sqlDeleteDatabase {
		if !database && !user {
			return nil
		}
		if err := d.verifyMySQLDedicatedAccount(ctx, target, logical, account.Password); err != nil {
			return err
		}
		if err := d.mysqlMaintenanceWrite(ctx, target, fmt.Sprintf("DROP DATABASE IF EXISTS `%s`; DROP USER IF EXISTS '%s'@'%%';", logical.Name, account.Username)); err != nil {
			return err
		}
		database, user, err = d.mysqlLogicalPresence(ctx, target, logical)
		if err != nil || database || user {
			return shared.Conflict("尚未确认数据库及专属账号已删除，请重试核实")
		}
		return nil
	}
	if !database || !user || !mysqlMaintenancePassword.MatchString(operation.Password) {
		return shared.Conflict("数据库或专属账号已变化")
	}
	if err := d.verifyMySQLDedicatedAccount(ctx, target, logical, operation.Password); err == nil {
		return nil
	}
	if err := d.verifyMySQLDedicatedAccount(ctx, target, logical, account.Password); err != nil {
		return err
	}
	if err := d.mysqlMaintenanceWrite(ctx, target, fmt.Sprintf("ALTER USER '%s'@'%%' IDENTIFIED BY '%s';", account.Username, operation.Password)); err != nil {
		return err
	}
	return d.verifyMySQLDedicatedAccount(ctx, target, logical, operation.Password)
}
