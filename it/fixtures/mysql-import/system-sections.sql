-- Host: localhost    Database: mysql
/*!50503 SET NAMES utf8mb4 */;
/*!50606 SET @OLD_INNODB_STATS_AUTO_RECALC=@@INNODB_STATS_AUTO_RECALC */;
/*!50606 SET GLOBAL INNODB_STATS_AUTO_RECALC=OFF */;
/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;

USE `mysql`;
CREATE TABLE should_skip (id integer);

-- Representative sections for schemas not emitted by the container dump.
CREATE DATABASE IF NOT EXISTS `sys`;
USE `sys`;
CREATE TABLE should_skip (id integer);

CREATE DATABASE IF NOT EXISTS `performance_schema`;
USE `performance_schema`;
CREATE TABLE should_skip (id integer);

CREATE DATABASE IF NOT EXISTS `information_schema`;
USE `information_schema`;
CREATE TABLE should_skip (id integer);

CREATE DATABASE IF NOT EXISTS `admin`;
USE `admin`;
CREATE TABLE users (id integer AUTO_INCREMENT PRIMARY KEY);
START TRANSACTION;
INSERT INTO users VALUES (0);
USE `mysql`;
COMMIT;
/*!50606 SET GLOBAL INNODB_STATS_AUTO_RECALC=@OLD_INNODB_STATS_AUTO_RECALC */;
/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;
