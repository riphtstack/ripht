<?php

declare(strict_types=1);

chdir('/');
echo json_encode([getlastmod(), getmyinode(), getmyuid(), get_current_user()], JSON_THROW_ON_ERROR);
