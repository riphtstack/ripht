<?php
chdir('/');
echo json_encode([getlastmod(), getmyinode(), getmyuid(), get_current_user()]);
