CREATE task:['uwb', 1] SET title = 'Deploy the relay', body = 'Roll out the relay service to the PC.';
CREATE task:['uwb', 2] SET title = 'Fix the login bug', body = 'Users were logged out after the deploy.';
CREATE task:['uwb', 3] SET title = 'Relay outage', body = 'Packets were dropped for an hour.';
CREATE task:['uwb', 4] SET title = 'Running the tests', body = 'Test runners were slow.';
CREATE note SET task = task:['uwb', 3], body = 'Packet loss traced to the switch.';
